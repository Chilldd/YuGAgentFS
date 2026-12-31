//! 只读分析编排：解析授权范围、扫描、快速指纹、完整哈希、主本选择、卷内并集模拟与单次统计。

use super::crypto::{QUICK_TOTAL_THRESHOLD, full_hash_with_buf, quick_fingerprint_with_buf};
use super::model::*;
use super::plan::{
    PhysicalSnapshot, plan_content_group, simulated_physical_after_plans, union_bytes,
};
use super::scan::{ScanRoot, ScannedFile, scan_roots, to_physical};
use super::{DedupOptions, DedupScope};
use crate::stats::{ExtentRun, OperationCollector, OperationStats, StageTimings};
use crate::storage::CancelToken;
use crate::storage::platform::{Chain, capabilities, id, local};
use crate::workspace::{DedupWorkspaceRecord, dedup_authorize_record, dedup_scope_resolution};
use crate::{Engine, Error, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

impl Engine {
    pub(super) fn plan_dedup_inner(&self, opts: &DedupOptions, execute: bool) -> Result<DedupPlan> {
        let started = Instant::now();
        let mut collector = OperationCollector::start(if execute {
            "dedup.execute"
        } else {
            "dedup.analyze"
        });
        let operation_id = collector.operation_id().to_owned();
        let mut samples = super::metrics::Samples::new();
        let res = plan_dedup_with(&operation_id, opts, started, execute, &mut samples);
        match &res {
            Ok(plan) => {
                collector.set_modes(Some(&plan.strategy.mode), Some(&plan.strategy.mode));
                collector.set_clone_flags(
                    Some(true),
                    plan.execution
                        .as_ref()
                        .map(|r| r.cloned_bytes == r.newly_shared_bytes),
                );
                collector.set_operation_stats(&plan.operation_stats);
                collector.set_data_complete(
                    plan.summary.complete
                        && plan.execution.as_ref().is_none_or(|r| r.skipped.is_empty()),
                );
                if let Some(first) = plan.scope.volumes.first() {
                    collector.set_volume_id(first.volume.clone());
                }

                if let [first] = plan.scope.roots.as_slice() {
                    collector.set_workspace_id(first.workspace_id.clone());
                }
            }
            Err(e) => {
                let mode = "whole-file";
                #[cfg(feature = "experimental-hybrid")]
                let mode = if opts.hybrid { "hybrid-64k" } else { mode };
                collector.set_modes(Some(mode), Some(mode));
                collector.set_clone_flags(Some(true), None);
                collector.set_data_complete(false);
                if let Some(bytes) = e
                    .data
                    .as_ref()
                    .and_then(|d| d["execution"]["clonedBytes"].as_u64())
                {
                    collector.set_bytes(None, Some(bytes), None);
                }
            }
        }
        if let Some(project) = res
            .as_ref()
            .ok()
            .and_then(|p| p.scope.project.as_ref())
            .or(samples.project.as_ref())
        {
            collector.set_project_key(project);
        }
        if samples.enabled {
            collector.set_dedup_metrics(samples.finish(&res));
        }
        let outcome = collector.finish_with_outcome(&res, |_, _| {});
        match res {
            Ok(mut plan) => {
                plan.persistence_status = outcome.status.as_str().to_owned();
                plan.persisted = outcome.operation_persisted;
                plan.timings.total_ms =
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                plan.timings.stage_timings.total_ms = plan.timings.total_ms as u128;
                plan.operation_stats.timings.total_ms = plan.timings.total_ms as u128;
                plan.operation_stats.timings = plan.timings.stage_timings.clone();
                if !outcome.warnings.is_empty() {
                    plan.warnings.extend(outcome.warnings);
                }
                Ok(plan)
            }
            Err(mut e) => {
                if matches!(
                    e.code,
                    "CANCELLED" | "TIMEOUT" | "READ_BUDGET_EXCEEDED" | "MEMORY_BUDGET_EXCEEDED"
                ) && e.data.is_none()
                {
                    let data = DedupFailureData {
                        operation_id,
                        dry_run: !execute,
                        partial: true,
                        warnings: outcome.warnings,
                        error: Error {
                            code: e.code,
                            stage: e.stage,
                            message: e.message.clone(),
                            path: e.path.clone(),
                            os_code: e.os_code,
                            data: None,
                        },
                    };
                    let mut data = serde_json::json!(data);
                    // 规划未完成时没有可执行的子计划，需重扫整个请求范围。
                    data["remainingScope"] = match &opts.scope {
                        DedupScope::Workspaces { targets, .. } => {
                            serde_json::json!({"workspaces":targets})
                        }
                        DedupScope::Project { repo, project } => {
                            serde_json::json!({"repo":repo,"project":project})
                        }
                    };
                    e.data = Some(Box::new(data));
                }
                Err(e)
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn plan_dedup_with(
    operation_id: &str,
    opts: &DedupOptions,
    started: Instant,
    execute: bool,
    samples: &mut super::metrics::Samples,
) -> Result<DedupPlan> {
    let cancel = opts.cancel.with_timeout(opts.limits.timeout);
    let mut budget = super::resources::Budget::new(&opts.limits)?;
    cancel.check()?;
    let mut timings = DedupTimings::default();
    let (repo_arg, project_arg, targets, kind): (PathBuf, Option<String>, Vec<String>, &str) =
        match &opts.scope {
            DedupScope::Project { repo, project } => (
                repo.clone(),
                project.clone(),
                Vec::new(),
                if project.is_some() {
                    "project"
                } else {
                    "current"
                },
            ),
            DedupScope::Workspaces {
                repo,
                project,
                targets,
            } => (repo.clone(), project.clone(), targets.clone(), "workspaces"),
        };
    if execute && kind == "current" {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "执行必须明确指定受管项目或工作空间",
        ));
    }
    if kind == "workspaces" && targets.is_empty() {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "请指定 --project 或 --workspace 选择受管范围",
        ));
    }
    if kind == "workspaces" && project_arg.is_some() {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "参数冲突：--project 与 --workspace 不能同时使用",
        ));
    }
    let repo = local(&repo_arg)?;
    let scope_chain = Chain::open(&repo)?;
    if !scope_chain.last().metadata()?.is_dir() {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "去重分析必须在受管项目或受管工作空间范围内使用",
        )
        .at(&repo));
    }
    let resolution = capabilities(scope_chain.last())?;
    let cluster_hint = resolution.cluster_bytes;
    let Some(management) = dedup_scope_resolution(&resolution.volume)? else {
        return Err(Error::new(
            "WORKSPACE_NOT_FOUND",
            "locate",
            "当前卷尚未初始化工作空间管理根",
        )
        .at(&repo));
    };
    let (records, record_errors) =
        crate::workspace::load_dedup_records(&management.root, &resolution.volume, &cancel)?;
    let mut warnings: Vec<String> = Vec::new();
    if !record_errors.is_empty() {
        warnings.push(format!(
            "存在 {} 条损坏的工作空间记录，已忽略",
            record_errors.len()
        ));
    }
    let project = project_arg;
    let mut selected = Vec::new();
    if kind == "workspaces" {
        let mut seen = HashSet::new();
        for target in &targets {
            let rec = select_target(&records, target)?;
            if seen.insert(rec.workspace_id.clone()) {
                selected.push(rec.clone());
            }
        }
    } else if let Some(key) = project.as_deref() {
        selected = records
            .into_iter()
            .filter(|r| r.project.as_deref() == Some(key))
            .collect();
        if selected.is_empty() {
            return Err(Error::new(
                "INVALID_ARGUMENT",
                "arguments",
                "指定的项目键未在当前受管卷中登记",
            )
            .at(key));
        }
    } else {
        // 仅允许当前路径的真实祖先目录，不能由来源仓库推断授权。
        selected = records
            .into_iter()
            .filter(|r| scope_chain.ids.contains(&r.id))
            .collect();
        if selected.len() != 1 {
            return Err(Error::new(
                "INVALID_ARGUMENT",
                "arguments",
                "当前目录未唯一对应受管工作空间，请指定 --project 或 --workspace",
            )
            .at(&repo));
        }
    }
    let mut roots: Vec<ScanRoot> = Vec::new();
    let mut root_reports: Vec<DedupRootInfo> = Vec::new();
    let mut skipped_pre: Vec<DedupSkip> = Vec::new();
    let mut roots_not_scanned = 0usize;
    let mut seen_roots: HashSet<String> = HashSet::new();
    let mut seen_root_ids: HashSet<(u64, [u8; 16])> = HashSet::new();
    let mut active_any = false;
    let mut locks = Vec::new();
    for rec in &selected {
        cancel.check()?;
        let display_name = rec
            .name
            .clone()
            .or_else(|| {
                rec.path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| rec.workspace_id.clone());
        let auth = dedup_authorize_record(rec, &management.root, &resolution.volume);
        if !auth.authorized {
            let reason = auth.skip_reason.unwrap_or("unauthorized");
            skipped_pre.push(DedupSkip {
                path: Some(rec.path.clone()),
                reason: reason.into(),
                detail: auth.detail.clone(),
            });
            root_reports.push(DedupRootInfo {
                workspace_id: rec.workspace_id.clone(),
                name: display_name,
                path: rec.path.clone(),
                project: rec.project.clone(),
                volume: None,
                cluster_bytes: None,
                active: false,
                eligible: false,
                excluded_files_due_to_skip: 0,
                scan_ok: false,
                skip_reason: Some(reason.into()),
                warnings: auth.detail.into_iter().collect(),
            });
            roots_not_scanned += 1;
            continue;
        }
        let chain = match Chain::open(&rec.path) {
            Ok(c) => c,
            Err(e) => {
                root_reports.push(DedupRootInfo {
                    workspace_id: rec.workspace_id.clone(),
                    name: display_name,
                    path: rec.path.clone(),
                    project: rec.project.clone(),
                    volume: None,
                    cluster_bytes: None,
                    active: false,
                    eligible: false,
                    excluded_files_due_to_skip: 0,
                    scan_ok: false,
                    skip_reason: Some(e.code.to_owned()),
                    warnings: vec![e.message.clone()],
                });
                skipped_pre.push(DedupSkip {
                    path: Some(rec.path.clone()),
                    reason: if e.os_code == Some(2) || e.os_code == Some(3) {
                        "missing-root".into()
                    } else {
                        "unreadable-root".into()
                    },
                    detail: Some(e.message.clone()),
                });
                roots_not_scanned += 1;
                continue;
            }
        };
        let dir_id = match id(chain.last()) {
            Ok(v) => v,
            Err(e) => {
                root_reports.push(DedupRootInfo {
                    workspace_id: rec.workspace_id.clone(),
                    name: display_name,
                    path: rec.path.clone(),
                    project: rec.project.clone(),
                    volume: None,
                    cluster_bytes: None,
                    active: false,
                    eligible: false,
                    excluded_files_due_to_skip: 0,
                    scan_ok: false,
                    skip_reason: Some(e.code.to_owned()),
                    warnings: vec![e.message.clone()],
                });
                skipped_pre.push(DedupSkip {
                    path: Some(rec.path.clone()),
                    reason: "unreadable-root".into(),
                    detail: Some(e.message.clone()),
                });
                roots_not_scanned += 1;
                continue;
            }
        };
        if dir_id != rec.id {
            root_reports.push(DedupRootInfo {
                workspace_id: rec.workspace_id.clone(),
                name: display_name,
                path: rec.path.clone(),
                project: rec.project.clone(),
                volume: None,
                cluster_bytes: None,
                active: false,
                eligible: false,
                excluded_files_due_to_skip: 0,
                scan_ok: false,
                skip_reason: Some("identity-mismatch".into()),
                warnings: vec!["工作空间目录身份与登记不符，已跳过".into()],
            });
            skipped_pre.push(DedupSkip {
                path: Some(rec.path.clone()),
                reason: "identity-mismatch".into(),
                detail: Some("目录身份与受管记录不一致".into()),
            });
            roots_not_scanned += 1;
            continue;
        }
        if !seen_root_ids.insert((dir_id.0, dir_id.1)) {
            continue;
        }
        if !seen_roots.insert(crate::storage::path_identity::canonical_path_key(&rec.path)) {
            continue;
        }
        let caps = capabilities(chain.last())?;
        if execute {
            if caps.cluster_bytes != 4096 || !caps.can_clone() || caps.file_system != "ReFS" {
                return Err(Error::new(
                    "CLONE_UNSUPPORTED",
                    "dedup",
                    "当前仅允许在已验证的 4 KiB 簇 ReFS 卷执行",
                )
                .at(&rec.path));
            }
            locks.push(crate::workspace::lock_for_dedup(rec, &cancel)?);
        }
        let active = !execute
            && crate::workspace::inspect_leases(&rec.workspace_id)?
                .iter()
                .any(|l| l.active);
        active_any |= active;
        if caps.file_system != "ReFS" || !caps.block_refcounting {
            root_reports.push(DedupRootInfo {
                workspace_id: rec.workspace_id.clone(),
                name: display_name,
                path: rec.path.clone(),
                project: rec.project.clone(),
                volume: Some(caps.volume.clone()),
                cluster_bytes: Some(caps.cluster_bytes),
                active,
                eligible: false,
                excluded_files_due_to_skip: 0,
                scan_ok: false,
                skip_reason: Some("unsupported-volume".into()),
                warnings: vec![format!(
                    "卷 {} 不支持 ReFS 块克隆，已跳过该范围",
                    caps.volume
                )],
            });
            skipped_pre.push(DedupSkip {
                path: Some(rec.path.clone()),
                reason: "unsupported-volume".into(),
                detail: Some(format!(
                    "文件系统 {}，blockRefcounting={}",
                    caps.file_system, caps.block_refcounting
                )),
            });
            roots_not_scanned += 1;
            continue;
        }
        if !caps.volume.eq_ignore_ascii_case(&resolution.volume) {
            root_reports.push(DedupRootInfo {
                workspace_id: rec.workspace_id.clone(),
                name: display_name,
                path: rec.path.clone(),
                project: rec.project.clone(),
                volume: Some(caps.volume.clone()),
                cluster_bytes: Some(caps.cluster_bytes),
                active,
                eligible: false,
                excluded_files_due_to_skip: 0,
                scan_ok: false,
                skip_reason: Some("volume-mismatch".into()),
                warnings: vec!["工作空间卷与项目卷不同，按卷独立处理".into()],
            });
            skipped_pre.push(DedupSkip {
                path: Some(rec.path.clone()),
                reason: "volume-mismatch".into(),
                detail: None,
            });
            roots_not_scanned += 1;
            continue;
        }
        roots.push(ScanRoot {
            workspace_id: rec.workspace_id.clone(),
            name: display_name,
            path: rec.path.clone(),
            project: rec.project.clone(),
            volume: caps.volume.clone(),
            cluster_bytes: caps.cluster_bytes,
            active,
            managed_cache_paths: rec.managed_cache_paths.clone(),
            expected_id: dir_id,
            expected_volume: caps.volume.clone(),
        });
    }
    if execute && (roots.is_empty() || roots.len() != selected.len() || !record_errors.is_empty()) {
        return Err(Error::new(
            "PATH_UNSAFE",
            "dedup",
            "所选工作空间未全部通过授权校验，已停止执行",
        ));
    }
    timings.resolve_ms = elapsed(started);
    samples.start(&roots);
    let scan_start = Instant::now();
    if opts.index != super::IndexMode::Disabled {
        for root in &roots {
            budget.memory(512 * 1024, &root.path)?;
        }
    }
    let mut scan = scan_roots(&roots, Some(&management.root), &mut budget, &cancel)?;
    scan.skipped.extend(skipped_pre);
    let mut skip_total: u64 = unique_skip_count(&scan.skipped);
    let mut warning_set: Vec<String> = Vec::new();
    for item in scan.warnings.iter().chain(warnings.iter()) {
        if !warning_set.contains(item) {
            warning_set.push(item.clone());
        }
    }
    scan.warnings = warning_set;
    if !root_reports.is_empty() {
        let mut by_id: BTreeMap<String, DedupRootInfo> = scan
            .roots
            .iter()
            .map(|r| (r.workspace_id.clone(), r.clone()))
            .collect();
        for r in root_reports {
            by_id.entry(r.workspace_id.clone()).or_insert(r);
        }
        scan.roots = by_id.into_values().collect();
    }
    timings.scan_ms = elapsed(scan_start);
    let mut summary = DedupSummary {
        scanned_files: scan.scanned_files,
        skipped_files: skip_total,
        hardlink_alias_groups: scan.hardlink_alias_groups,
        reuse_capabilities_queries: scan
            .capability_queries
            .saturating_sub(scan.capability_system_queries),
        complete: roots_not_scanned == 0,
        ..Default::default()
    };
    // 按卷和文件长度分组；无配对文件不做哈希。
    let mut length_groups: BTreeMap<(String, u64), Vec<usize>> = BTreeMap::new();
    for (idx, f) in scan.files.iter().enumerate() {
        if f.eligible_for_copy && f.logical_bytes > 0 {
            length_groups
                .entry((f.volume.clone(), f.logical_bytes))
                .or_default()
                .push(idx);
        }
    }
    let mut considered: Vec<usize> = Vec::new();
    let mut paired_groups = 0usize;
    for members in length_groups.values() {
        if members.len() < 2 {
            continue;
        }
        paired_groups += 1;
        considered.extend(members.iter().copied());
    }
    considered.sort_unstable();
    summary.file_system_groups = paired_groups as u64;
    summary.considered_files = considered.len() as u64;
    // 快速指纹（头尾 4 KiB 或整文件不大于 8 KiB）；读取字节与状态按文件累计。
    let fp_start = Instant::now();
    let mut cache = super::index::Cache::load(
        &roots,
        &scan.files,
        opts.index,
        operation_id,
        &cancel,
        &mut scan.warnings,
    )?;
    let mut changed_files = BTreeSet::new();
    let mut derived_full = HashSet::new();
    let mut stage = DigestStage {
        files: &scan.files,
        cancel: &cancel,
        threads: opts.limits.threads,
        budget: &mut budget,
        skipped: &mut scan.skipped,
        changed: &mut changed_files,
        derived_full: &mut derived_full,
        cache: &mut cache,
    };
    let (quick_read, quick_hits) = stage.run(&considered, false)?;
    timings.fingerprint_ms = elapsed(fp_start);
    summary.quick_fingerprint_read_bytes = quick_read;
    summary.fingerprint_bytes = quick_read;
    summary.fingerprint_hits = quick_hits;
    let hash_start = Instant::now();
    let mut fingerprint_groups: BTreeMap<(&str, u64, String), Vec<usize>> = BTreeMap::new();
    for &idx in &considered {
        let file = &scan.files[idx];
        if let Some(hex) = stage.cache.quick.get(&idx) {
            summary.quick_fingerprint_files += 1;
            fingerprint_groups
                .entry((&file.volume, file.logical_bytes, hex.clone()))
                .or_default()
                .push(idx);
        }
    }
    let matched: Vec<_> = fingerprint_groups
        .into_values()
        .filter(|v| v.len() > 1)
        .flatten()
        .collect();
    samples.full_candidates = matched.len();
    let (full_read, full_hits) = stage.run(&matched, true)?;
    timings.hash_ms = elapsed(hash_start);
    summary.full_hash_hits = full_hits;
    summary.full_hash_read_bytes = full_read;
    summary.full_hash_bytes = full_read;
    summary.hash_read_bytes = quick_read.saturating_add(full_read);
    summary.changed_during_scan_files = changed_files.len() as u64;
    skip_total = unique_skip_count(&scan.skipped);
    summary.skipped_files = skip_total;
    summary.complete = roots_not_scanned == 0
        && scan.roots.len() == roots.len()
        && scan.roots.iter().all(|r| r.scan_ok)
        && changed_files.is_empty()
        && !scan.skipped.iter().any(|s| {
            s.reason.starts_with("unreadable")
                || s.reason.starts_with("unknown-")
                || s.reason == "gone"
        });
    // 完整内容相同（同卷、同长度、同 SHA-256）才构成内容组。
    let plan_start = Instant::now();
    let mut content_groups_map: BTreeMap<(String, u64, String), Vec<usize>> = BTreeMap::new();
    for idx in matched {
        let Some(hex) = cache.full.get(&idx) else {
            continue;
        };
        summary.full_hash_files += 1;
        if changed_files.contains(&idx) {
            continue;
        }
        content_groups_map
            .entry((
                scan.files[idx].volume.clone(),
                scan.files[idx].logical_bytes,
                hex.clone(),
            ))
            .or_default()
            .push(idx);
    }
    let mut groups: Vec<Vec<usize>> = content_groups_map
        .into_values()
        .filter(|v| v.len() >= 2)
        .collect();
    for g in &mut groups {
        g.sort_by(|a, b| {
            scan.files[*a]
                .file_id
                .cmp(&scan.files[*b].file_id)
                .then_with(|| scan.files[*a].path.cmp(&scan.files[*b].path))
        });
    }
    groups.sort_by(|a, b| {
        let (fa, fb) = (&scan.files[a[0]], &scan.files[b[0]]);
        fa.volume
            .cmp(&fb.volume)
            .then_with(|| fa.logical_bytes.cmp(&fb.logical_bytes))
            .then_with(|| fa.file_id.cmp(&fb.file_id))
    });
    // 卷内物理区间总数与模拟：逐组只把本组文件映射替换为主本对应区间；范围外仍被引用的旧簇不重复估算。
    let volumes: BTreeMap<String, u64> = {
        let mut m = BTreeMap::new();
        for f in &scan.files {
            m.entry(f.volume.clone()).or_insert(f.cluster_bytes);
        }
        for v in &scan.volumes {
            m.insert(v.volume.clone(), v.cluster_bytes);
        }
        m
    };
    // 一次性建立逐卷模拟后的文件映射：先按文件保留当前映射，再按内容组替换，
    // 最终逐卷汇总为物理并集（仅排序一次），避免逐组全量扫描与旧簇误删。
    let mut simulated_ranges: Vec<Vec<(u64, u64)>> = scan
        .files
        .iter()
        .map(|f| file_physical_ranges(&f.mappings))
        .collect();
    // 每个文件首次出现于哪个内容组（用于判断是否被其它组共享）；同内容文件只在一个组内。
    let mut group_of_file: HashMap<usize, usize> = HashMap::new();
    for (gi, g) in groups.iter().enumerate() {
        for &idx in g {
            group_of_file.insert(idx, gi);
        }
    }
    let mut content_group_reports: Vec<ContentGroupReport> = Vec::new();
    let mut planned_clones: Vec<PlannedClone> = Vec::new();
    let mut fully_shared: HashSet<usize> = HashSet::new();
    let mut partial_shared: HashSet<usize> = HashSet::new();
    for g in &groups {
        cancel.check()?;
        let snaps: Vec<PhysicalSnapshot> = g.iter().map(|i| to_physical(&scan.files[*i])).collect();
        let cluster_bytes = snaps[0].cluster_bytes;
        let (master_pos, plans, ..) = plan_content_group(&snaps, &[], cluster_bytes);
        // 将本组文件替换为模拟后的映射：主本不变，非主本按克隆区间替换。
        for (pos, member_idx) in g.iter().enumerate() {
            if pos == master_pos {
                continue;
            }
            let spans: Vec<(u64, u64, u64)> = plans[pos]
                .spans
                .iter()
                .map(|s| (s.target_offset, s.length, s.source_lcn))
                .collect();
            simulated_ranges[*member_idx] =
                simulated_physical_after_plans(&snaps[pos], &spans, cluster_bytes);
        }
        let master_idx = g[master_pos];
        let master = &scan.files[master_idx];
        // 以规划函数给出的 spans 构造对外 `plannedClones`。
        let mut group_plans: Vec<PlannedClone> = Vec::new();
        for (pos, member_idx) in g.iter().enumerate() {
            if pos == master_pos {
                continue;
            }
            let member = &scan.files[*member_idx];
            for span in &plans[pos].spans {
                group_plans.push(PlannedClone {
                    source: master.path.clone(),
                    target: member.path.clone(),
                    source_offset: span.target_offset,
                    target_offset: span.target_offset,
                    length: span.length,
                    source_volume: master.volume.clone(),
                    target_volume: member.volume.clone(),
                    source_file_id: master.file_id.clone(),
                    target_file_id: member.file_id.clone(),
                    clusters: span.clusters,
                    source_lcn: span.source_lcn,
                    target_lcn: span.target_lcn,
                    already_shared_clusters: plans[pos].already_shared_clusters,
                });
            }
        }
        // 成员完整共享判断（直接复用 plan_content_group 已算出的共享簇数与克隆区间）。
        let aligned = master.logical_bytes.checked_div(cluster_bytes).unwrap_or(0);
        let mut group_already = 0u64;
        let mut group_planned_bytes = 0u64;
        let mut master_fully_shared = g.len() > 1 && aligned > 0;
        for (pos, member_idx) in g.iter().enumerate() {
            if pos == master_pos {
                continue;
            }
            let shared_clusters = plans[pos].already_shared_clusters;
            group_already =
                group_already.saturating_add(shared_clusters.saturating_mul(cluster_bytes));
            group_planned_bytes = group_planned_bytes
                .saturating_add(plans[pos].spans.iter().map(|s| s.length).sum::<u64>());
            if shared_clusters > 0 && shared_clusters >= aligned && aligned > 0 {
                fully_shared.insert(*member_idx);
            } else if shared_clusters > 0 {
                partial_shared.insert(*member_idx);
            }
            if shared_clusters != aligned {
                master_fully_shared = false;
            }
        }
        if master_fully_shared {
            fully_shared.insert(master_idx);
        }
        // 逻辑重复按完整文件长度扣除一份代表计算（含非对齐尾部）；已共享/拟克隆仍按完整簇。
        let group_logical_bytes = master.logical_bytes;
        summary.logical_duplicate_bytes = summary
            .logical_duplicate_bytes
            .saturating_add(group_logical_bytes.saturating_mul((g.len() - 1) as u64));
        summary.already_shared_bytes = summary.already_shared_bytes.saturating_add(group_already);
        summary.planned_clone_bytes = summary
            .planned_clone_bytes
            .saturating_add(group_planned_bytes);
        planned_clones.extend(group_plans.iter().cloned());
        content_group_reports.push(ContentGroupReport {
            volume: master.volume.clone(),
            length: master.logical_bytes,
            master: master.path.clone(),
            members: g.iter().map(|i| scan.files[*i].path.clone()).collect(),
            logical_duplicate_bytes: group_logical_bytes.saturating_mul((g.len() - 1) as u64),
            already_shared_bytes: group_already,
            planned_clone_bytes: group_planned_bytes,
            estimated_reclaimable_bytes: 0,
            planned_clones: group_plans,
            skip_reasons: g
                .iter()
                .enumerate()
                .filter(|(pos, _)| *pos != master_pos)
                .map(|(pos, idx)| DedupSkip {
                    path: Some(scan.files[*idx].path.clone()),
                    reason: if fully_shared.contains(idx) {
                        "fully-shared".into()
                    } else if partial_shared.contains(idx) {
                        "partial-shared".into()
                    } else {
                        "planned-clone".into()
                    },
                    detail: Some(format!("主本 {}", plans[pos].master_index)),
                })
                .collect(),
        });
    }
    // 卷级并集与模拟结果。
    let mut volume_estimates: Vec<VolumePhysicalEstimate> = Vec::new();
    for (volume, cluster_bytes) in &volumes {
        let after_ranges: Vec<(u64, u64)> = scan
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| &f.volume == volume)
            .flat_map(|(idx, _)| simulated_ranges[idx].iter().copied())
            .collect();
        // 按卷一次归属旧簇。仍有任何引用的区间不计，多个组共同释放的区间只归给最后一组。
        let mut events = Vec::new();
        let retained = content_group_reports.len();
        for (idx, f) in scan
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| &f.volume == volume)
        {
            let owner = group_of_file.get(&idx).copied().unwrap_or(retained);
            for r in f.mappings.iter().filter(|r| r.lcn >= 0 && r.clusters > 0) {
                let start = r.lcn as u64;
                let end = start.saturating_add(r.clusters);
                events.extend([(start, owner, true), (end, owner, false)]);
            }
        }
        for &(start, end) in &after_ranges {
            events.extend([(start, retained, true), (end, retained, false)]);
        }
        events.sort_unstable();
        let mut active = BTreeMap::<usize, usize>::new();
        let mut previous = 0;
        let mut before = 0u64;
        for (pos, owner, entering) in events {
            if let Some((&last, _)) = active.last_key_value() {
                let bytes = (pos - previous) * cluster_bytes;
                before += bytes;
                if last != retained {
                    content_group_reports[last].estimated_reclaimable_bytes += bytes;
                }
            }
            previous = pos;
            if entering {
                *active.entry(owner).or_default() += 1;
            } else if let Some(count) = active.get_mut(&owner) {
                *count -= 1;
                if *count == 0 {
                    active.remove(&owner);
                }
            }
        }
        let after = union_bytes(&after_ranges).saturating_mul(*cluster_bytes);
        let mut unalloc = 0u64;
        let mut unknown = 0u64;
        let mut tail = 0u64;
        for f in scan
            .files
            .iter()
            .filter(|f| &f.volume == volume && f.eligible_for_copy && f.tail_bytes > 0)
        {
            unalloc = unalloc.saturating_add(f.coverage.sparse_hole_bytes);
            unknown = unknown.saturating_add(f.unknown_mapping_bytes);
            if tail == 0 {
                tail = f.tail_bytes;
            }
        }
        for f in scan
            .files
            .iter()
            .filter(|f| &f.volume == volume && !f.eligible_for_copy)
        {
            unalloc = unalloc.saturating_add(f.coverage.sparse_hole_bytes);
            unknown = unknown.saturating_add(f.unknown_mapping_bytes);
        }
        let estimate = VolumePhysicalEstimate {
            volume: volume.clone(),
            cluster_bytes: *cluster_bytes,
            mapped_union_bytes: before,
            simulated_mapped_union_bytes: after,
            estimated_reclaimable_bytes: before.saturating_sub(after),
            unallocated_or_delayed_bytes: unalloc,
            unknown_mapping_bytes: unknown,
            tail_bytes: tail,
            complete: summary.complete,
        };
        summary.mapped_physical_union_bytes = summary
            .mapped_physical_union_bytes
            .saturating_add(estimate.mapped_union_bytes);
        summary.simulated_mapped_physical_union_bytes = summary
            .simulated_mapped_physical_union_bytes
            .saturating_add(estimate.simulated_mapped_union_bytes);
        summary.estimated_reclaimable_bytes = summary
            .estimated_reclaimable_bytes
            .saturating_add(estimate.estimated_reclaimable_bytes);
        summary.unallocated_or_delayed_bytes = summary
            .unallocated_or_delayed_bytes
            .saturating_add(estimate.unallocated_or_delayed_bytes);
        summary.unknown_mapping_bytes = summary
            .unknown_mapping_bytes
            .saturating_add(estimate.unknown_mapping_bytes);
        summary.tail_bytes = summary.tail_bytes.saturating_add(estimate.tail_bytes);
        volume_estimates.push(estimate);
    }
    summary.content_groups = content_group_reports.len() as u64;
    timings.plan_ms = elapsed(plan_start);
    // 文件列表（同 FileId 多目录项只保留一份代表；完全共享或部分共享标记）。
    let mut file_infos: Vec<DedupFileInfo> = Vec::new();
    for (idx, f) in scan.files.iter().enumerate() {
        let mut info = to_file_info(f);
        info.fully_shared = fully_shared.contains(&idx);
        info.partial_shared = partial_shared.contains(&idx) && !info.fully_shared;
        file_infos.push(info);
    }
    // 组织最终报告。
    let scope_report = DedupScopeReport {
        kind: kind.into(),
        project: project.clone(),
        management_root: Some(management.root.clone()),
        volumes: scan.volumes.clone(),
        roots: scan.roots.clone(),
        warnings: vec![],
    };
    let counts = crate::Counts {
        skipped: summary.skipped_files,
        logical_bytes: file_infos
            .iter()
            .map(|f| f.logical_bytes)
            .fold(0u64, u64::saturating_add),
        ..Default::default()
    };
    let total_ms = elapsed(started);
    let stage_timings = StageTimings {
        total_ms: total_ms as u128,
        scan_ms: timings.scan_ms as u128,
        git_ms: 0,
        storage_ms: 0,
        verify_ms: 0,
    };
    timings.stage_timings = stage_timings.clone();
    timings.total_ms = total_ms;
    let operation_stats = OperationStats {
        requested_strategy: "whole-file".into(),
        actual_strategy: "whole-file".into(),
        scanned_files: summary.scanned_files,
        counts,
        timings: stage_timings,
        skip_reasons: scan
            .skipped
            .iter()
            .fold(BTreeMap::<String, u64>::new(), |mut acc, s| {
                *acc.entry(s.reason.clone()).or_default() += 1;
                acc
            })
            .into_iter()
            .map(|(reason, count)| crate::stats::ReasonCount::new(reason, count))
            .collect(),
        ..Default::default()
    };
    if active_any {
        let msg = "结果为扫描时估算，活跃工作空间可能在扫描期间变化";
        if !scan.warnings.iter().any(|w| w == msg) {
            scan.warnings.push(msg.into());
        }
    }
    let notes = vec![
        "只读分析，不调用克隆接口，不修改候选文件或属性；分析结果不授予任何写入权限".into(),
        "estimatedReclaimableBytes 仅表示扫描范围内模拟替换后的物理并集减少，范围外引用、分配状态变化与异步回收可能使实际回收量不同".into(),
        "完整内容相同仍逐字节比较尾部；非对齐尾部保持原样，稀疏、延迟分配及未知映射不参与克隆并单列统计".into(),
        "物理并集按卷和实际簇大小计算；同卷同 FileId 的硬链接别名只统计一次并单独列出".into(),
    ];
    let mut plan = DedupPlan {
        #[cfg(feature = "experimental-hybrid")]
        hybrid: None,
        operation_id: operation_id.to_owned(),
        mode: "whole-file".into(),
        dry_run: !execute,
        execute,
        execution: None,
        readonly: !execute,
        scope: scope_report,
        strategy: DedupStrategyInfo {
            mode: "whole-file".into(),
            whole_file_only: true,
            block_size: cluster_hint,
            keep_tail: true,
            hash_algorithm: "sha256".into(),
            quick_fingerprint: "head-tail-4k".into(),
        },
        timings,
        summary,
        volume_estimates,
        files: file_infos,
        hardlinks: scan.hardlinks,
        content_groups: content_group_reports,
        planned_clones,
        skipped: scan.skipped,
        warnings: scan.warnings,
        notes,
        unmanaged_writes: Vec::new(),
        operation_stats,
        persistence_status: "disabled".into(),
        persisted: false,
    };
    cancel.check()?;
    if opts.index != super::IndexMode::Disabled {
        plan.notes
            .push("管理区可能更新可重建的 SQLite 去重索引和操作统计，索引不保存物理映射。".into());
    }
    if opts.index == super::IndexMode::Rebuild {
        if plan.summary.complete {
            cache.rebuild(&roots, operation_id, &cancel, &mut plan.warnings)?;
        } else {
            plan.warnings
                .push("扫描不完整，保留已有索引并跳过重建".into());
        }
    }
    cache.save(
        &scan.files,
        operation_id,
        plan.summary.complete,
        &cancel,
        &mut plan.warnings,
    )?;
    let mut updated_extents = HashMap::new();
    if execute {
        plan.notes[0] =
            "已声明停写。概要和空间预计值来自执行前扫描，实际克隆和复核结果见 execution。".into();
        updated_extents = super::execute::apply(&mut plan, &roots, &cancel, &mut budget, &cache)?;
    }
    #[cfg(feature = "experimental-hybrid")]
    if opts.hybrid {
        super::hybrid::run(&mut plan, &roots, &cancel, &mut budget, &cache)?;
        if let Some(h) = &plan.hybrid {
            for r in &h.ranges {
                if r.actual_extents.is_some() {
                    updated_extents.remove(&plan.files[r.target].path);
                }
            }
        }
    }
    if samples.enabled {
        samples.measure(&plan, &roots, &updated_extents, &cancel);
    }
    Ok(plan)
}

fn elapsed(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn unique_skip_count(items: &[DedupSkip]) -> u64 {
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let mut total = 0u64;
    for item in items {
        let key = (
            item.path
                .as_ref()
                .map(|p| p.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default(),
            item.reason.clone(),
        );
        if seen.insert(key) {
            total = total.saturating_add(1);
        }
    }
    total
}

fn file_physical_ranges(mappings: &[ExtentRun]) -> Vec<(u64, u64)> {
    mappings
        .iter()
        .filter(|r| r.lcn >= 0 && r.clusters > 0)
        .map(|r| {
            let l = r.lcn as u64;
            (l, l.saturating_add(r.clusters))
        })
        .collect()
}

fn fingerprint_file(
    file: &ScannedFile,
    cancel: &CancelToken,
    read_bytes: &mut u64,
    buf: &mut [u8],
) -> Result<std::result::Result<String, Option<&'static str>>> {
    let handle = match super::scan::reopen_unchanged(file)? {
        Some(h) => h,
        None => return Ok(Err(None)),
    };
    let fp = match quick_fingerprint_with_buf(&handle, file.logical_bytes, cancel, buf) {
        Ok(v) => v,
        Err(e) if e.code == "CANCELLED" => return Err(e),
        Err(e) if e.os_code.is_some() => {
            return Ok(Err(Some(
                if e.os_code == Some(5) || e.os_code == Some(32) || e.os_code == Some(33) {
                    "fingerprint-unreadable"
                } else {
                    "fingerprint-changed"
                },
            )));
        }
        Err(e) => return Err(e),
    };
    *read_bytes = read_bytes.saturating_add(fp.read_bytes);
    let matches = match super::scan::still_matches(file, &handle) {
        Ok(v) => v,
        Err(e) if e.os_code.is_some() => return Ok(Err(Some("fingerprint-changed"))),
        Err(e) => return Err(e),
    };
    if !matches {
        return Ok(Err(None));
    }
    Ok(Ok(fp.hex))
}

fn hash_file(
    file: &ScannedFile,
    cancel: &CancelToken,
    read_bytes: &mut u64,
    buf: &mut [u8],
) -> Result<std::result::Result<String, Option<&'static str>>> {
    let handle = match super::scan::reopen_unchanged(file)? {
        Some(h) => h,
        None => return Ok(Err(None)),
    };
    let (hex, read) = match full_hash_with_buf(&handle, file.logical_bytes, cancel, buf) {
        Ok(v) => v,
        Err(e) if e.code == "SCANNED_FILE_CHANGED" => return Ok(Err(None)),
        Err(e) if e.code == "CANCELLED" => return Err(e),
        Err(e) if e.os_code.is_some() => {
            return Ok(Err(Some(
                if e.os_code == Some(5) || e.os_code == Some(32) || e.os_code == Some(33) {
                    "hash-unreadable"
                } else {
                    "hash-changed"
                },
            )));
        }
        Err(e) => return Err(e),
    };
    *read_bytes = read_bytes.saturating_add(read);
    let matches = match super::scan::still_matches(file, &handle) {
        Ok(v) => v,
        Err(e) if e.os_code.is_some() => return Ok(Err(Some("hash-changed"))),
        Err(e) => return Err(e),
    };
    if !matches {
        return Ok(Err(None));
    }
    Ok(Ok(hex))
}

fn to_file_info(f: &ScannedFile) -> DedupFileInfo {
    DedupFileInfo {
        workspace_id: f.workspace_id.clone(),
        path: f.path.clone(),
        relative_path: f.relative_path.clone(),
        volume: f.volume.clone(),
        file_id: f.file_id.clone(),
        logical_bytes: f.logical_bytes,
        allocated_bytes: f.allocated_bytes,
        cluster_bytes: f.cluster_bytes,
        nlinks: f.nlinks,
        attrs: f.attrs,
        last_write_time: f.last_write_time,
        change_time: f.change_time,
        copy_eligible: f.eligible_for_copy,
        skip_reason: f.scan_skip_reason.clone(),
        fully_shared: false,
        partial_shared: false,
        mapping_complete: f.mapping_complete,
        coverage: f.coverage.clone(),
        mappings: f
            .mappings
            .iter()
            .map(|r| DedupExtent {
                vcn_start: r.vcn_start,
                lcn: r.lcn,
                clusters: r.clusters,
            })
            .collect(),
        unknown_bytes: f.unknown_mapping_bytes,
        tail_bytes: f.tail_bytes,
    }
}

fn select_target<'a>(
    records: &'a [DedupWorkspaceRecord],
    target: &str,
) -> Result<&'a DedupWorkspaceRecord> {
    if target.trim().is_empty() {
        return Err(Error::new(
            "INVALID_ARGUMENT",
            "arguments",
            "工作空间标识不能为空",
        ));
    }
    let filtered: Vec<&DedupWorkspaceRecord> = records.iter().collect();
    if let Some(found) = filtered.iter().find(|r| r.workspace_id == target) {
        return Ok(found);
    }
    if let Ok(abs_target) = local(Path::new(target))
        && let Some(found) = filtered
            .iter()
            .find(|r| crate::storage::path_identity::path_eq(&r.path, &abs_target))
    {
        return Ok(found);
    }
    let mut matches: Vec<&DedupWorkspaceRecord> = filtered
        .into_iter()
        .filter(|r| {
            r.path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(target))
                || r.name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(target))
        })
        .collect();
    match matches.len() {
        0 => {
            Err(Error::new("WORKSPACE_NOT_FOUND", "locate", "未找到匹配的受管工作空间").at(target))
        }
        1 => Ok(matches.remove(0)),
        _ => Err(Error::new(
            "AMBIGUOUS_TARGET",
            "locate",
            "匹配到多个同名工作空间，请改用 workspaceId",
        )),
    }
}

struct DigestStage<'a> {
    files: &'a [ScannedFile],
    cancel: &'a CancelToken,
    threads: usize,
    budget: &'a mut super::resources::Budget,
    skipped: &'a mut Vec<DedupSkip>,
    changed: &'a mut BTreeSet<usize>,
    /// 本轮在快速指纹阶段已完整读取并直接得到整文件 SHA-256 的小文件（不大于 8 KiB）。
    derived_full: &'a mut HashSet<usize>,
    cache: &'a mut super::index::Cache,
}

impl DigestStage<'_> {
    fn run(&mut self, ids: &[usize], full: bool) -> Result<(u64, u64)> {
        let mut hits = 0;
        let mut bytes = 0;
        let files = self.files;
        let cancel = self.cancel;
        let mut pending = Vec::new();
        for &i in ids {
            cancel.check()?;
            let f = &files[i];
            if full {
                if self.derived_full.contains(&i) {
                    continue;
                }
                if self.cache.full.contains_key(&i) {
                    hits += 1;
                    continue;
                }
            } else if self.cache.quick.contains_key(&i) {
                hits += 1;
                continue;
            }
            self.budget.read(
                if full {
                    f.logical_bytes
                } else {
                    f.logical_bytes.min(QUICK_TOTAL_THRESHOLD)
                },
                &f.path,
            )?;
            pending.push(i);
        }
        if pending.is_empty() {
            return Ok((bytes, hits));
        }
        let buf_len = if full {
            256 * 1024
        } else {
            QUICK_TOTAL_THRESHOLD as usize
        };
        let digest = if full { hash_file } else { fingerprint_file };
        let workers = self.threads.min(pending.len());
        let results = if workers == 1 {
            let mut buf = vec![0u8; buf_len];
            let mut out = Vec::with_capacity(pending.len());
            for &i in &pending {
                cancel.check()?;
                let mut read = 0;
                let result = digest(&files[i], cancel, &mut read, &mut buf)?;
                out.push((i, result, read));
            }
            out
        } else {
            let next = AtomicUsize::new(0);
            std::thread::scope(|scope| -> Result<Vec<_>> {
                let mut jobs = Vec::with_capacity(workers);
                for _ in 0..workers {
                    let next = &next;
                    let pending = &pending;
                    jobs.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        let mut buf = vec![0u8; buf_len];
                        let mut local = Vec::new();
                        loop {
                            let pos = next.fetch_add(1, Ordering::Relaxed);
                            if pos >= pending.len() {
                                break;
                            }
                            cancel.check()?;
                            let i = pending[pos];
                            let mut read = 0;
                            let result = digest(&files[i], cancel, &mut read, &mut buf)?;
                            local.push((i, result, read));
                        }
                        Ok::<_, Error>(local)
                    })?);
                }
                let mut all = Vec::with_capacity(pending.len());
                for job in jobs {
                    all.extend(job.join().expect("摘要线程异常退出")?);
                }
                Ok(all)
            })?
        };
        for (i, result, read) in results {
            bytes += read;
            match result {
                Ok(hex) => {
                    if full {
                        self.cache.full.insert(i, hex);
                    } else {
                        if files[i].logical_bytes <= QUICK_TOTAL_THRESHOLD {
                            self.cache.full.insert(i, hex.clone());
                            self.derived_full.insert(i);
                        }
                        self.cache.quick.insert(i, hex);
                    }
                }
                Err(reason) => {
                    self.cache.invalidate(i);
                    self.derived_full.remove(&i);
                    self.changed.insert(i);
                    self.skipped.push(DedupSkip {
                        path: Some(files[i].path.clone()),
                        reason: reason.unwrap_or("changed-during-scan").into(),
                        detail: Some("读取内容时文件状态或权限变化".into()),
                    });
                }
            }
        }
        Ok((bytes, hits))
    }
}
