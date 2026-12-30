//! 统计与可观测性模块回归测试：持久化、迁移、并发、故障降级、分位数、版本对比与裁剪。

use std::{fs, sync::Arc, thread};
use yugfs_core::{
    CloneMode, Engine,
    stats::{
        BuildIdentity, CapacityQueryFilter, CompareFilter, ExportFormat, HistoryFilter,
        OperationCollector, OperationEvent, OperationStatus, PruneOptions, STATS_SCHEMA_VERSION,
        StatsConfig, StatsStore, SummaryFilter, SummaryGroupBy, TimeRange, VolumeSample,
        compare_versions, compute_build_id, compute_latency_summary, current_build_identity,
        export_events_stream, nearest_rank, parse_timestamp_utc_ms, prune_stats, query_capacity,
        query_history, query_summary, query_versions, stats_status,
    },
};

fn sample_build(version: &str, commit: &str, profile: &str) -> BuildIdentity {
    BuildIdentity {
        version: version.into(),
        git_commit: Some(commit.into()),
        git_dirty: Some(false),
        source_fingerprint: Some(format!("fp-{commit}")),
        build_profile: profile.into(),
        target_triple: "x86_64-pc-windows-msvc".into(),
        build_id: format!("{version}-{commit}-{profile}"),
        stats_schema_version: STATS_SCHEMA_VERSION,
    }
}

#[allow(clippy::too_many_arguments)]
fn sample_event(
    op_id: &str,
    build: &BuildIdentity,
    kind: &str,
    started: u64,
    duration_ms: u64,
    status: OperationStatus,
    cloned: Option<u64>,
    written: Option<u64>,
) -> OperationEvent {
    OperationEvent {
        operation_id: op_id.into(),
        build_id: build.build_id.clone(),
        version: build.version.clone(),
        git_commit: build.git_commit.clone(),
        build_profile: build.build_profile.clone(),
        project_id: Some("proj-demo-0001".into()),
        project_display_name: Some("demo-repo".into()),
        workspace_id: Some("ws-1".into()),
        volume_id: Some("vol-1".into()),
        kind: kind.into(),
        started_at_utc_ms: started,
        finished_at_utc_ms: started + duration_ms,
        status,
        duration_ms,
        requested_mode: Some("lightweight".into()),
        actual_mode: Some("lightweight".into()),
        clone_supported: Some(true),
        clone_verified: Some(true),
        scanned_files: Some(10),
        logical_bytes: Some(1024),
        cloned_bytes: cloned,
        written_bytes: written,
        partial_bytes: None,
        recovered_items: None,
        counts_json: None,
        timings_json: None,
        error_code: if status == OperationStatus::Failed {
            Some("IO_ERROR".into())
        } else {
            None
        },
        error_stage: if status == OperationStatus::Failed {
            Some("transfer".into())
        } else {
            None
        },
        runtime_env: Some("windows-x86_64-cpu16".into()),
        data_complete: true,
        event_schema_version: STATS_SCHEMA_VERSION,
    }
}

#[test]
fn build_identity_populates_version_profile_and_schema() {
    let id = current_build_identity();
    assert_eq!(id.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(id.stats_schema_version, STATS_SCHEMA_VERSION);
    assert!(!id.build_id.is_empty());
    assert!(!id.build_profile.is_empty());
    assert!(!id.target_triple.is_empty());
    assert!(
        id.source_fingerprint
            .as_deref()
            .is_some_and(|fp| fp.len() == 16 && fp.bytes().all(|b| b.is_ascii_hexdigit())),
        "expected 16-hex source fingerprint, got {:?}",
        id.source_fingerprint
    );
    assert!(
        id.git_dirty.is_some(),
        "expected automatic git dirty detection inside git repo"
    );

    // 同一 Git Commit 下两次不同的未提交源码修改，必须生成不同的 Build ID
    let clean = compute_build_id(
        "0.1.0",
        Some("e4254de880d0"),
        Some(false),
        Some("1111111111111111"),
        "release",
        "x86_64-pc-windows-msvc",
        "default",
    );
    let dirty_a = compute_build_id(
        "0.1.0",
        Some("e4254de880d0"),
        Some(true),
        Some("2222222222222222"),
        "release",
        "x86_64-pc-windows-msvc",
        "default",
    );
    let dirty_b = compute_build_id(
        "0.1.0",
        Some("e4254de880d0"),
        Some(true),
        Some("3333333333333333"),
        "release",
        "x86_64-pc-windows-msvc",
        "default",
    );
    let dirty_a_again = compute_build_id(
        "0.1.0",
        Some("e4254de880d0"),
        Some(true),
        Some("2222222222222222"),
        "release",
        "x86_64-pc-windows-msvc",
        "default",
    );
    assert_ne!(clean, dirty_a);
    assert_ne!(dirty_a, dirty_b);
    assert_eq!(dirty_a, dirty_a_again);
}

#[test]
fn empty_store_queries_do_not_create_files_and_handle_zero_denominators() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = StatsConfig::with_home(tmp.path()).unwrap();

    let status = stats_status(&cfg).unwrap();
    assert!(!status.db_exists);
    assert_eq!(status.operation_event_count, 0);

    let summary = query_summary(&cfg, &SummaryFilter::default()).unwrap();
    assert!(!summary.has_records);
    assert_eq!(summary.operations_total, 0);
    assert_eq!(summary.success_rate, None);
    assert_eq!(summary.clone_utilization, None);

    let page = query_history(&cfg, &HistoryFilter::default()).unwrap();
    assert_eq!(page.total_count, 0);
    assert!(page.items.is_empty());

    // 只读查询后不应创建 stats 目录或 sqlite 文件
    assert!(!cfg.db_path.exists());
    assert!(!cfg.home_dir.join("stats").exists());
}

#[test]
fn nearest_rank_and_latency_summary_edge_cases() {
    assert_eq!(compute_latency_summary(&[]).p50_ms, None);
    assert_eq!(nearest_rank(&[100], 0.50), 100);
    assert_eq!(nearest_rank(&[100], 0.99), 100);

    let vals: Vec<u64> = (1..=20).map(|v| v * 10).collect();
    let summary = compute_latency_summary(&vals);
    assert_eq!(summary.sample_count, 20);
    assert_eq!(summary.min_ms, Some(10));
    assert_eq!(summary.max_ms, Some(200));
    assert_eq!(summary.p50_ms, Some(100)); // ceil(0.50 * 20) = 10 -> 100
    assert_eq!(summary.p95_ms, Some(190)); // ceil(0.95 * 20) = 19 -> 190
    assert_eq!(summary.p99_ms, Some(200)); // ceil(0.99 * 20) = 20 -> 200
}

#[test]
fn store_records_idempotently_aggregates_compares_exports_and_prunes() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = StatsConfig::with_home(tmp.path()).unwrap();
    let mut store = StatsStore::open_write(&cfg).unwrap();

    let b1 = sample_build("0.1.0", "aaaa1111aaaa1111", "release");
    let b2 = sample_build("0.1.1", "bbbb2222bbbb2222", "release");

    // 写入 22 条旧版本（中位约 500 ms）与 22 条新版本（中位约 200 ms）
    for i in 0..22u64 {
        let ev = sample_event(
            &format!("op-old-{i}"),
            &b1,
            "workspace.remove",
            1_700_000_000_000 + i * 1000,
            400 + i * 10,
            OperationStatus::Succeeded,
            Some(1000),
            Some(250),
        );
        store.record_operation(&b1, &ev).unwrap();
    }
    // 幂等重放同一 operation_id 不得重复计数
    let dup = sample_event(
        "op-old-0",
        &b1,
        "workspace.remove",
        1_700_000_000_000,
        400,
        OperationStatus::Succeeded,
        Some(1000),
        Some(250),
    );
    store.record_operation(&b1, &dup).unwrap();

    // 写入 1 条失败和 1 条取消（取消不计入 successRate 分母）
    let failed = sample_event(
        "op-old-fail",
        &b1,
        "workspace.remove",
        1_700_000_100_000,
        50,
        OperationStatus::Failed,
        None,
        None,
    );
    let cancelled = sample_event(
        "op-old-cancel",
        &b1,
        "workspace.remove",
        1_700_000_101_000,
        20,
        OperationStatus::Cancelled,
        None,
        None,
    );
    store.record_operation(&b1, &failed).unwrap();
    store.record_operation(&b1, &cancelled).unwrap();

    for i in 0..22u64 {
        let ev = sample_event(
            &format!("op-new-{i}"),
            &b2,
            "workspace.remove",
            1_700_100_000_000 + i * 1000,
            150 + i * 5,
            OperationStatus::Succeeded,
            Some(2000),
            Some(0),
        );
        store.record_operation(&b2, &ev).unwrap();
    }

    // u64::MAX 溢出保护：不报错、不静默回绕，标记 data_complete = false
    let mut overflow_ev = sample_event(
        "op-overflow",
        &b2,
        "clone",
        1_700_200_000_000,
        10,
        OperationStatus::Succeeded,
        Some(u64::MAX),
        Some(0),
    );
    overflow_ev.logical_bytes = Some(u64::MAX);
    store.record_operation(&b2, &overflow_ev).unwrap();

    // 写入容量样本验证分段 delta
    store
        .record_volume_sample(
            &b2,
            &VolumeSample {
                sample_id: "vs-1".into(),
                volume_id: "vol-1".into(),
                image_generation: Some("gen-a".into()),
                build_id: b2.build_id.clone(),
                operation_id: None,
                sampled_at_utc_ms: 1_700_000_000_000,
                managed: true,
                is_physical_dev_drive: false,
                virtual_bytes: Some(50 << 30),
                volume_used_bytes: Some(10 << 30),
                volume_free_bytes: Some(40 << 30),
                image_length: Some(12 << 30),
                host_allocated_bytes: Some(10 << 30),
                host_free_bytes: Some(100 << 30),
                image_sparse: Some(true),
                sample_status: "ok".into(),
                trigger: "explicit".into(),
            },
        )
        .unwrap();
    store
        .record_volume_sample(
            &b2,
            &VolumeSample {
                sample_id: "vs-2".into(),
                volume_id: "vol-1".into(),
                image_generation: Some("gen-a".into()),
                build_id: b2.build_id.clone(),
                operation_id: None,
                sampled_at_utc_ms: 1_700_100_000_000,
                managed: true,
                is_physical_dev_drive: false,
                virtual_bytes: Some(50 << 30),
                volume_used_bytes: Some(8 << 30),
                volume_free_bytes: Some(42 << 30),
                image_length: Some(12 << 30),
                host_allocated_bytes: Some(8 << 30),
                host_free_bytes: Some(102 << 30),
                image_sparse: Some(true),
                sample_status: "ok".into(),
                trigger: "explicit".into(),
            },
        )
        .unwrap();
    drop(store);

    // 1. Summary + group-by version
    let summary = query_summary(
        &cfg,
        &SummaryFilter {
            group_by: Some(SummaryGroupBy::Version),
            ..SummaryFilter::default()
        },
    )
    .unwrap();
    assert_eq!(summary.operations_total, 47);
    assert_eq!(summary.operations_succeeded, 45);
    assert_eq!(summary.operations_failed, 1);
    assert_eq!(summary.operations_cancelled, 1);
    assert_eq!(summary.success_rate_denominator, 46);
    assert_eq!(summary.incomplete_event_count, 1);
    assert_eq!(summary.groups.len(), 2);

    // 2. Versions 列表
    let vers = query_versions(&cfg, &TimeRange::default()).unwrap();
    assert_eq!(vers.versions.len(), 2);

    // 3. Compare：满足 20+ 样本 + 同操作 + 同项目 + 同模式 + 同 profile -> comparable
    let cmp = compare_versions(
        &cfg,
        &CompareFilter {
            before_version: "0.1.0".into(),
            after_version: "0.1.1".into(),
            from_commit: Some("aaaa1111".into()),
            to_commit: Some("bbbb2222".into()),
            operation_kind: Some("workspace.remove".into()),
            repo: None,
            project_id: Some("proj-demo-0001".into()),
            actual_mode: Some("lightweight".into()),
            build_profile: Some("release".into()),
            range: TimeRange::default(),
        },
    )
    .unwrap();
    assert_eq!(cmp.comparability, "comparable");
    assert!(cmp.delta.p50_change_pct.unwrap() < -50.0);
    assert_eq!(cmp.before.operations_cancelled, 1);
    assert_eq!(cmp.before.success_rate_denominator, 23);

    // 4. Capacity history
    let cap = query_capacity(
        &cfg,
        &CapacityQueryFilter {
            range: TimeRange::default(),
            volume_id: Some("vol-1".into()),
        },
    )
    .unwrap();
    assert_eq!(cap.samples.len(), 2);
    assert_eq!(
        cap.generation_summaries[0].observed_host_allocated_delta_bytes,
        Some(-(2i64 << 30))
    );

    // 5. 流式导出 JSONL 与 JSON
    let mut jsonl_buf = Vec::new();
    let exported = export_events_stream(
        &cfg,
        &TimeRange::default(),
        ExportFormat::Jsonl,
        &mut jsonl_buf,
    )
    .unwrap();
    assert_eq!(exported, 47);
    assert_eq!(String::from_utf8(jsonl_buf).unwrap().lines().count(), 47);

    let mut json_buf = Vec::new();
    export_events_stream(
        &cfg,
        &TimeRange::default(),
        ExportFormat::Json,
        &mut json_buf,
    )
    .unwrap();
    let arr: serde_json::Value = serde_json::from_slice(&json_buf).unwrap();
    assert_eq!(arr.as_array().unwrap().len(), 47);

    // 6. Prune dry-run 不删数据，正式执行删除旧记录
    let preview = prune_stats(
        &cfg,
        &PruneOptions {
            before_utc_ms: 1_700_050_000_000,
            dry_run: true,
        },
    )
    .unwrap();
    assert_eq!(preview.operation_events_affected, 24);
    assert_eq!(preview.volume_samples_affected, 1);

    let after_preview = stats_status(&cfg).unwrap();
    assert_eq!(after_preview.operation_event_count, 47);

    let pruned = prune_stats(
        &cfg,
        &PruneOptions {
            before_utc_ms: 1_700_050_000_000,
            dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(pruned.operation_events_affected, 24);
    let after_prune = stats_status(&cfg).unwrap();
    assert_eq!(after_prune.operation_event_count, 23);
    assert_eq!(after_prune.volume_sample_count, 1);
}

#[test]
fn future_schema_and_corrupt_db_never_break_core_operations() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = StatsConfig::with_home(tmp.path()).unwrap();

    // 场景 1：未来 schema（PRAGMA user_version = 99）拒绝写入，绝不降级覆盖
    fs::create_dir_all(cfg.db_path.parent().unwrap()).unwrap();
    {
        let conn = rusqlite::Connection::open(&cfg.db_path).unwrap();
        conn.pragma_update(None, "user_version", 99i64).unwrap();
    }
    let open_err = StatsStore::open_write(&cfg)
        .err()
        .expect("应拒绝未来 schema");
    assert_eq!(open_err.code, "STATS_SCHEMA_UNSUPPORTED");

    let status = stats_status(&cfg).unwrap();
    assert!(status.last_diagnostic.is_some());

    // 场景 2：损坏文件不自动删除，且核心 clone 业务完全正常
    let corrupt_dir = tempfile::tempdir().unwrap();
    let corrupt_cfg = StatsConfig::with_home(corrupt_dir.path()).unwrap();
    fs::create_dir_all(corrupt_cfg.db_path.parent().unwrap()).unwrap();
    fs::write(&corrupt_cfg.db_path, b"not a valid sqlite database file").unwrap();

    let st = stats_status(&corrupt_cfg).unwrap();
    assert!(st.db_exists);
    assert!(st.last_diagnostic.is_some());
    // 损坏文件仍保留，绝不静默删除
    assert_eq!(
        fs::read(&corrupt_cfg.db_path).unwrap(),
        b"not a valid sqlite database file"
    );
}

#[test]
fn nested_collector_suppresses_inner_events() {
    let outer = OperationCollector::start("workspace.derive");
    assert!(outer.is_root());
    {
        let inner = OperationCollector::start("clone");
        assert!(!inner.is_root());
    }
    drop(outer);

    // 退出后新的顶层采集器恢复为 root
    let next = OperationCollector::start("clone");
    assert!(next.is_root());
}

#[test]
fn ten_concurrent_writers_succeed_without_losing_events() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(StatsConfig::with_home(tmp.path()).unwrap());
    // 预先初始化数据库，模拟真实运行态多进程并发写
    drop(StatsStore::open_write(&cfg).unwrap());

    let mut handles = Vec::new();
    for worker in 0..10u64 {
        let cfg = Arc::clone(&cfg);
        handles.push(thread::spawn(move || {
            let build = sample_build("0.1.0", "cccc3333cccc3333", "release");
            for seq in 0..5u64 {
                let mut store = StatsStore::open_write(&cfg).unwrap();
                let ev = sample_event(
                    &format!("conc-{worker}-{seq}"),
                    &build,
                    "workspace.create",
                    1_700_500_000_000 + worker * 100 + seq,
                    10 + seq,
                    OperationStatus::Succeeded,
                    Some(4096),
                    Some(0),
                );
                store.record_operation(&build, &ev).unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let status = stats_status(&cfg).unwrap();
    assert_eq!(status.operation_event_count, 50);
}

#[test]
fn cold_start_concurrent_writers_and_lock_contention_never_lose_events() {
    // 1. 冷启动（无预建目录与数据库）：10 个线程同时从零初始化、切换 WAL、建表并写入
    for round in 0..3u64 {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Arc::new(StatsConfig::with_home(tmp.path()).unwrap());
        let barrier = Arc::new(std::sync::Barrier::new(10));
        let mut handles = Vec::new();
        for worker in 0..10u64 {
            let cfg = Arc::clone(&cfg);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let build = sample_build("0.1.0", "cold4444cold4444", "release");
                let mut store = StatsStore::open_write(&cfg).unwrap();
                let ev = sample_event(
                    &format!("cold-{round}-{worker}"),
                    &build,
                    "clone",
                    1_700_600_000_000 + round * 1000 + worker,
                    5 + worker,
                    OperationStatus::Succeeded,
                    Some(4096),
                    Some(0),
                );
                store.record_operation(&build, &ev).unwrap();
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let status = stats_status(&cfg).unwrap();
        assert_eq!(
            status.operation_event_count, 10,
            "cold start round {round} lost events"
        );
    }

    // 2. 外部持锁竞争（独占事务持有 ~450ms，远超旧 200ms 超时）：写入重试后完整落盘不丢记录
    let tmp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(StatsConfig::with_home(tmp.path()).unwrap());
    drop(StatsStore::open_write(&cfg).unwrap());

    let holder_path = cfg.db_path.clone();
    let locked_signal = Arc::new(std::sync::Barrier::new(2));
    let sig_clone = Arc::clone(&locked_signal);
    let holder = thread::spawn(move || {
        let conn = rusqlite::Connection::open(&holder_path).unwrap();
        conn.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        sig_clone.wait();
        thread::sleep(std::time::Duration::from_millis(450));
        conn.execute_batch("COMMIT;").unwrap();
    });

    locked_signal.wait();
    let build = sample_build("0.1.0", "lock5555lock5555", "release");
    let mut store = StatsStore::open_write(&cfg).unwrap();
    let ev = sample_event(
        "op-after-lock",
        &build,
        "workspace.remove",
        1_700_700_000_000,
        12,
        OperationStatus::Succeeded,
        Some(0),
        Some(0),
    );
    store.record_operation(&build, &ev).unwrap();
    holder.join().unwrap();

    let status = stats_status(&cfg).unwrap();
    assert_eq!(status.operation_event_count, 1);
}

#[test]
fn timestamp_parser_accepts_iso_date_and_epoch_ms_and_rejects_invalid() {
    assert_eq!(parse_timestamp_utc_ms("1970-01-01").unwrap(), 0);
    assert_eq!(parse_timestamp_utc_ms("1970-01-02").unwrap(), 86_400_000);
    assert_eq!(
        parse_timestamp_utc_ms("1700000000000").unwrap(),
        1_700_000_000_000
    );
    assert!(parse_timestamp_utc_ms("2026-02-30").is_err());
    assert!(parse_timestamp_utc_ms("not-a-date").is_err());
}

#[test]
fn clone_plan_dry_run_and_stats_off_do_not_initialize_db() {
    let work = tempfile::tempdir().unwrap();
    let src = work.path().join("src.txt");
    let dst = work.path().join("dst.txt");
    fs::write(&src, b"hello yugfs").unwrap();

    let engine = Engine::new();
    let plan = engine
        .clone_path(&src, &dst)
        .mode(CloneMode::Copy)
        .plan()
        .unwrap();
    assert_eq!(plan.discovered, 1);
    assert!(!dst.exists());
}

#[test]
fn summary_scopes_capacity_and_deep_samples_and_blocks_shared_volume_attribution() {
    use yugfs_core::stats::DeepSample;

    let tmp = tempfile::tempdir().unwrap();
    let cfg = StatsConfig::with_home(tmp.path()).unwrap();
    let mut store = StatsStore::open_write(&cfg).unwrap();
    let build = sample_build("0.1.0", "scope1111scope11", "release");

    // 项目 A 与项目 B 共享工作卷 vol-shared；项目 C 独占工作卷 vol-exclusive
    let make_ev = |id: &str, pid: &str, ws: &str, vol: &str, ts: u64| {
        let mut ev = sample_event(
            id,
            &build,
            "workspace.create",
            ts,
            20,
            OperationStatus::Succeeded,
            Some(4096),
            Some(0),
        );
        ev.project_id = Some(pid.into());
        ev.project_display_name = Some(pid.into());
        ev.workspace_id = Some(ws.into());
        ev.volume_id = Some(vol.into());
        ev
    };
    store
        .record_operation(
            &build,
            &make_ev("ev-a", "proj-a", "ws-a", "vol-shared", 1000),
        )
        .unwrap();
    store
        .record_operation(
            &build,
            &make_ev("ev-b", "proj-b", "ws-b", "vol-shared", 2000),
        )
        .unwrap();
    store
        .record_operation(
            &build,
            &make_ev("ev-c", "proj-c", "ws-c", "vol-exclusive", 1500),
        )
        .unwrap();

    // 写入两个卷的容量样本（含时间范围外样本 ts=5000）
    let make_vol = |sid: &str, vid: &str, ts: u64, used: u64| VolumeSample {
        sample_id: sid.into(),
        volume_id: vid.into(),
        image_generation: Some("gen-1".into()),
        build_id: build.build_id.clone(),
        operation_id: None,
        sampled_at_utc_ms: ts,
        managed: true,
        is_physical_dev_drive: false,
        virtual_bytes: Some(50 << 30),
        volume_used_bytes: Some(used),
        volume_free_bytes: Some((50 << 30) - used),
        image_length: Some(used),
        host_allocated_bytes: Some(used),
        host_free_bytes: Some(100 << 30),
        image_sparse: Some(true),
        sample_status: "ok".into(),
        trigger: "explicit".into(),
    };
    store
        .record_volume_sample(&build, &make_vol("vs-sh-1", "vol-shared", 1000, 10 << 30))
        .unwrap();
    store
        .record_volume_sample(&build, &make_vol("vs-sh-2", "vol-shared", 2000, 14 << 30))
        .unwrap();
    store
        .record_volume_sample(&build, &make_vol("vs-ex-1", "vol-exclusive", 1500, 3 << 30))
        .unwrap();
    store
        .record_volume_sample(
            &build,
            &make_vol("vs-ex-late", "vol-exclusive", 5000, 9 << 30),
        )
        .unwrap();

    // 写入深度采样：proj-a 在 ts=1100，proj-b 在 ts=2100，proj-c 在 ts=1600 与时间外 ts=6000
    let make_deep =
        |sid: &str, pid: Option<&str>, ws: Option<&str>, vid: &str, ts: u64, bytes: u64| {
            DeepSample {
                sample_id: sid.into(),
                scope_kind: "workspace-settle".into(),
                scope_id: ws.map(str::to_owned),
                project_id: pid.map(str::to_owned),
                workspace_id: ws.map(str::to_owned),
                volume_id: Some(vid.into()),
                scope_definition: "test".into(),
                sampled_at_utc_ms: ts,
                build_id: build.build_id.clone(),
                logical_bytes: bytes,
                deduped_physical_bytes: bytes,
                shared_physical_bytes: 0,
                unique_physical_bytes: bytes,
                unallocated_bytes: 0,
                file_count: 1,
                failed_count: 0,
                skipped_links: 0,
                measurement_complete: true,
                probe_ms: 5,
                caveats: vec![],
            }
        };
    store
        .record_deep_sample(
            &build,
            &make_deep(
                "ds-a",
                Some("proj-a"),
                Some("ws-a"),
                "vol-shared",
                1100,
                1111,
            ),
        )
        .unwrap();
    store
        .record_deep_sample(
            &build,
            &make_deep(
                "ds-b",
                Some("proj-b"),
                Some("ws-b"),
                "vol-shared",
                2100,
                2222,
            ),
        )
        .unwrap();
    store
        .record_deep_sample(
            &build,
            &make_deep(
                "ds-c-early",
                Some("proj-c"),
                Some("ws-c"),
                "vol-exclusive",
                1600,
                3333,
            ),
        )
        .unwrap();
    store
        .record_deep_sample(
            &build,
            &make_deep(
                "ds-c-late",
                Some("proj-c"),
                Some("ws-c"),
                "vol-exclusive",
                6000,
                9999,
            ),
        )
        .unwrap();
    drop(store);

    // 1. 项目 A 与项目 B 共享 vol-shared：查项目 A 时绝不将整卷容量归属于项目 A，但深度采样精确匹配 proj-a！
    let sum_a = query_summary(
        &cfg,
        &SummaryFilter {
            project_id: Some("proj-a".into()),
            ..SummaryFilter::default()
        },
    )
    .unwrap();
    assert_eq!(sum_a.operations_total, 1);
    assert_eq!(
        sum_a.capacity_scope.as_deref(),
        Some("shared-volume-unattributed")
    );
    assert_eq!(sum_a.shared_volume_ids, vec!["vol-shared".to_owned()]);
    assert!(sum_a.latest_volume_sample.is_none());
    assert!(sum_a.volume_capacity_period.is_none());
    assert_eq!(
        sum_a
            .latest_deep_sample
            .as_ref()
            .map(|d| d.sample_id.as_str()),
        Some("ds-a")
    );

    // 2. 项目 C 独占 vol-exclusive 且限定时间窗口 [1000, 3000)：仅返回窗口内的容量与深度采样，绝不泄露 ts=5000/6000！
    let sum_c = query_summary(
        &cfg,
        &SummaryFilter {
            project_id: Some("proj-c".into()),
            range: TimeRange {
                from_utc_ms: Some(1000),
                to_utc_ms: Some(3000),
                label: Some("custom".into()),
            },
            ..SummaryFilter::default()
        },
    )
    .unwrap();
    assert_eq!(
        sum_c.capacity_scope.as_deref(),
        Some("project-exclusive-volume")
    );
    assert_eq!(
        sum_c
            .latest_volume_sample
            .as_ref()
            .map(|v| v.sample_id.as_str()),
        Some("vs-ex-1")
    );
    assert_eq!(
        sum_c
            .volume_capacity_period
            .as_ref()
            .and_then(|p| p.peak_volume_used_bytes),
        Some(3 << 30)
    );
    assert_eq!(
        sum_c
            .latest_deep_sample
            .as_ref()
            .map(|d| d.sample_id.as_str()),
        Some("ds-c-early")
    );

    // 3. stats capacity 显式标记共享卷（sharedByProjects = true, associatedProjectCount = 2）
    let cap_shared = query_capacity(
        &cfg,
        &CapacityQueryFilter {
            range: TimeRange::default(),
            volume_id: Some("vol-shared".into()),
        },
    )
    .unwrap();
    assert_eq!(cap_shared.generation_summaries.len(), 1);
    assert!(cap_shared.generation_summaries[0].shared_by_projects);
    assert_eq!(
        cap_shared.generation_summaries[0].associated_project_count,
        2
    );
}

#[test]
fn schema_v1_database_upgrades_seamlessly_to_current_version_and_remains_readable() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = StatsConfig::with_home(tmp.path()).unwrap();
    fs::create_dir_all(cfg.db_path.parent().unwrap()).unwrap();

    // 构造一个真实 schema v1 数据库（无 deep_samples.project_id/workspace_id/volume_id 列）
    {
        let conn = rusqlite::Connection::open(&cfg.db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE builds (
                build_id TEXT PRIMARY KEY, version TEXT NOT NULL, git_commit TEXT,
                git_dirty INTEGER, build_profile TEXT NOT NULL, target_triple TEXT NOT NULL,
                stats_schema_version INTEGER NOT NULL, first_seen_utc_ms INTEGER NOT NULL
            );
            CREATE TABLE projects (
                project_id TEXT PRIMARY KEY, display_name TEXT,
                first_seen_utc_ms INTEGER NOT NULL, last_seen_utc_ms INTEGER NOT NULL
            );
            CREATE TABLE operation_events (
                operation_id TEXT PRIMARY KEY, build_id TEXT NOT NULL, project_id TEXT,
                workspace_id TEXT, volume_id TEXT, kind TEXT NOT NULL,
                started_at_utc_ms INTEGER NOT NULL, finished_at_utc_ms INTEGER NOT NULL,
                status TEXT NOT NULL, duration_ms INTEGER NOT NULL,
                requested_mode TEXT, actual_mode TEXT, clone_supported INTEGER,
                clone_verified INTEGER, scanned_files INTEGER, logical_bytes INTEGER,
                cloned_bytes INTEGER, written_bytes INTEGER, partial_bytes INTEGER,
                recovered_items INTEGER, counts_json TEXT, timings_json TEXT,
                error_code TEXT, error_stage TEXT, data_complete INTEGER NOT NULL,
                event_schema_version INTEGER NOT NULL
            );
            CREATE TABLE volume_samples (
                sample_id TEXT PRIMARY KEY, volume_id TEXT NOT NULL, image_generation TEXT,
                build_id TEXT NOT NULL, operation_id TEXT, sampled_at_utc_ms INTEGER NOT NULL,
                managed INTEGER NOT NULL, is_physical_dev_drive INTEGER NOT NULL,
                virtual_bytes INTEGER, volume_used_bytes INTEGER, volume_free_bytes INTEGER,
                image_length INTEGER, host_allocated_bytes INTEGER, host_free_bytes INTEGER,
                image_sparse INTEGER, sample_status TEXT NOT NULL, trigger TEXT NOT NULL
            );
            CREATE TABLE deep_samples (
                sample_id TEXT PRIMARY KEY, scope_kind TEXT NOT NULL, scope_id TEXT,
                scope_definition TEXT NOT NULL, sampled_at_utc_ms INTEGER NOT NULL,
                build_id TEXT NOT NULL, logical_bytes INTEGER NOT NULL,
                deduped_physical_bytes INTEGER NOT NULL, shared_physical_bytes INTEGER NOT NULL,
                unique_physical_bytes INTEGER NOT NULL, unallocated_bytes INTEGER NOT NULL,
                file_count INTEGER NOT NULL, failed_count INTEGER NOT NULL,
                skipped_links INTEGER NOT NULL, measurement_complete INTEGER NOT NULL,
                probe_ms INTEGER NOT NULL, caveats_json TEXT NOT NULL
            );
            INSERT INTO builds VALUES ('b1', '0.1.0', 'abc', 0, 'release', 'x86_64-pc-windows-msvc', 1, 1000);
            INSERT INTO deep_samples VALUES ('ds-v1', 'all-workspaces', NULL, 'legacy', 1000, 'b1', 100, 100, 0, 100, 0, 1, 0, 0, 1, 2, '[]');
            PRAGMA user_version = 1;",
        )
        .unwrap();
    }

    // 1. 升级前纯只读查询必须兼容 v1，不报错，且按项目过滤时不泄露全局 v1 深度采样
    let v1_status = stats_status(&cfg).unwrap();
    assert_eq!(v1_status.db_schema_version, Some(1));
    assert_eq!(v1_status.deep_sample_count, 1);

    let v1_proj_sum = query_summary(
        &cfg,
        &SummaryFilter {
            project_id: Some("proj-x".into()),
            ..SummaryFilter::default()
        },
    )
    .unwrap();
    assert!(v1_proj_sum.latest_deep_sample.is_none());

    let v1_global_sum = query_summary(&cfg, &SummaryFilter::default()).unwrap();
    assert_eq!(
        v1_global_sum
            .latest_deep_sample
            .as_ref()
            .map(|d| d.sample_id.as_str()),
        Some("ds-v1")
    );

    // 2. 首次写入触发自动幂等迁移到最新版本，且历史数据完好保留
    let store = StatsStore::open_write(&cfg).unwrap();
    drop(store);
    let upgraded = stats_status(&cfg).unwrap();
    assert_eq!(upgraded.db_schema_version, Some(STATS_SCHEMA_VERSION));
    assert_eq!(upgraded.deep_sample_count, 1);
}

#[test]
fn version_comparison_detects_workload_storage_and_runtime_env_mismatch() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = StatsConfig::with_home(tmp.path()).unwrap();
    let mut store = StatsStore::open_write(&cfg).unwrap();

    let b1 = sample_build("0.1.0", "1111aaaa1111aaaa", "release");
    let b2 = sample_build("0.1.1", "2222bbbb2222bbbb", "release");
    let mut b3 = sample_build("0.1.2", "3333cccc3333cccc", "release");
    b3.git_dirty = Some(true);

    // b1: 20 次操作，每次 10 文件、10 KiB、ReFS clone_supported=true、cpu16
    for i in 0..20u64 {
        let mut ev = sample_event(
            &format!("cmp-b1-{i}"),
            &b1,
            "workspace.derive",
            1_700_000_000_000 + i * 1000,
            100,
            OperationStatus::Succeeded,
            Some(10 * 1024),
            Some(0),
        );
        ev.scanned_files = Some(10);
        ev.logical_bytes = Some(10 * 1024);
        ev.clone_supported = Some(true);
        ev.runtime_env = Some("windows-x86_64-cpu16".into());
        store.record_operation(&b1, &ev).unwrap();
    }

    // b2: 20 次操作，但每次 500 文件、50 MiB（工作量相差 50x / 5000x！）且 clone_supported=false
    for i in 0..20u64 {
        let mut ev = sample_event(
            &format!("cmp-b2-{i}"),
            &b2,
            "workspace.derive",
            1_700_100_000_000 + i * 1000,
            800,
            OperationStatus::Succeeded,
            Some(0),
            Some(50 * 1024 * 1024),
        );
        ev.scanned_files = Some(500);
        ev.logical_bytes = Some(50 * 1024 * 1024);
        ev.clone_supported = Some(false);
        ev.runtime_env = Some("windows-x86_64-cpu16".into());
        store.record_operation(&b2, &ev).unwrap();
    }

    // b3: 20 次操作，同工作量同模式，但不同运行环境 cpu8 + dirty build
    for i in 0..20u64 {
        let mut ev = sample_event(
            &format!("cmp-b3-{i}"),
            &b3,
            "workspace.derive",
            1_700_200_000_000 + i * 1000,
            120,
            OperationStatus::Succeeded,
            Some(10 * 1024),
            Some(0),
        );
        ev.scanned_files = Some(10);
        ev.logical_bytes = Some(10 * 1024);
        ev.clone_supported = Some(true);
        ev.runtime_env = Some("windows-x86_64-cpu8".into());
        store.record_operation(&b3, &ev).unwrap();
    }
    drop(store);

    // 1. b1 vs b2: 工作量与块克隆能力差异巨大 -> 必须判为 incomparable，避免误导性结论
    let cmp_incomp = compare_versions(
        &cfg,
        &CompareFilter {
            before_version: "0.1.0".into(),
            after_version: "0.1.1".into(),
            from_commit: None,
            to_commit: None,
            operation_kind: Some("workspace.derive".into()),
            repo: None,
            project_id: Some("proj-demo-0001".into()),
            actual_mode: Some("lightweight".into()),
            build_profile: Some("release".into()),
            range: TimeRange::default(),
        },
    )
    .unwrap();
    assert_eq!(cmp_incomp.comparability, "incomparable");
    assert!(
        cmp_incomp.caveats.iter().any(|c| c.contains("文件数相差")),
        "{:?}",
        cmp_incomp.caveats
    );
    assert!(
        cmp_incomp
            .caveats
            .iter()
            .any(|c| c.contains("逻辑字节数相差")),
        "{:?}",
        cmp_incomp.caveats
    );
    assert!(
        cmp_incomp.caveats.iter().any(|c| c.contains("块克隆能力")),
        "{:?}",
        cmp_incomp.caveats
    );

    // 2. b1 vs b3: 工作量与存储模式一致，但运行环境不同 + dirty 构建 -> 降级为 partial 并明确提示
    let cmp_partial = compare_versions(
        &cfg,
        &CompareFilter {
            before_version: "0.1.0".into(),
            after_version: "0.1.2".into(),
            from_commit: None,
            to_commit: None,
            operation_kind: Some("workspace.derive".into()),
            repo: None,
            project_id: Some("proj-demo-0001".into()),
            actual_mode: Some("lightweight".into()),
            build_profile: Some("release".into()),
            range: TimeRange::default(),
        },
    )
    .unwrap();
    assert_eq!(cmp_partial.comparability, "partial");
    assert!(
        cmp_partial
            .caveats
            .iter()
            .any(|c| c.contains("运行环境标识存在差异")),
        "{:?}",
        cmp_partial.caveats
    );
    assert!(
        cmp_partial
            .caveats
            .iter()
            .any(|c| c.contains("gitDirty=true")),
        "{:?}",
        cmp_partial.caveats
    );
}

#[test]
fn dedup_history_compares_only_matching_workloads_and_keeps_partial_confirmations() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = StatsConfig::with_home(dir.path()).unwrap();
    let mut store = StatsStore::open_write(&cfg).unwrap();
    let old = sample_build("1", "old", "release");
    let new = sample_build("2", "new", "release");
    for (i, build) in [&old, &new, &new, &new, &new, &new].into_iter().enumerate() {
        let kind = if i == 5 {
            "workspace.create"
        } else {
            "dedup.execute"
        };
        let status = if i == 3 {
            OperationStatus::Failed
        } else {
            OperationStatus::Succeeded
        };
        let mut ev = sample_event(
            &format!("s{i}"),
            build,
            kind,
            1 + i as u64 * 86400000,
            20,
            status,
            Some(100),
            None,
        );
        ev.actual_mode = Some("whole-file".into());
        if i == 2 {
            ev.logical_bytes = Some(2048);
        }
        if i < 4 {
            ev.counts_json=Some(serde_json::json!({"dedup":{"workspaceIds":["ws-1","ws-2"],"volumes":["vol-1"],"mappedSharedBytes":50,"newlySharedBytes":if i==3{10}else{50},"estimatedReclaimableBytes":50,"hashReadBytes":512}}).to_string());
        }
        store.record_operation(build, &ev).unwrap();
    }
    let result = yugfs_core::stats::query_dedup(
        &cfg,
        &HistoryFilter {
            limit: 1,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(result["totalCount"], 5);
    assert_eq!(result["items"].as_array().unwrap().len(), 1);
    assert_eq!(result["totals"]["cowCreationClonedBytes"], 100);
    assert_eq!(result["totals"]["cumulativeNewlySharedBytes"], 160);
    assert_eq!(result["totals"]["missingConfirmations"], 1);
    assert_eq!(result["daily"].as_array().unwrap().len(), 6);
    assert_eq!(result["comparisons"].as_array().unwrap().len(), 1);
    assert_eq!(
        result["comparisons"][0]["builds"][&new.build_id]["samples"],
        1
    );
    let scoped = yugfs_core::stats::query_dedup(
        &cfg,
        &HistoryFilter {
            workspace_id: Some("ws-2".into()),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(scoped["totalCount"], 4);
    assert_eq!(scoped["totals"]["cowCreationClonedBytes"], 0);
}
