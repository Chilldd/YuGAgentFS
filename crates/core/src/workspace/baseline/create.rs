use super::{
    BASELINE_IMMUTABILITY_MODE, BASELINE_SOURCE_STABILITY_NOTE, Baseline, BaselineCreateOptions,
    integrity::{compute_entry_content_digest, protect_entry_readonly},
    lock::BaselineLock,
    mode_label,
    record::{BaselineEntry, BaselineRecord, save_baseline_record},
};
use crate::{
    CloneMode, Engine, Error, Result, operation_id,
    storage::platform::{Chain, absent, capabilities, final_path, id, local, name},
    unsafe_path,
    workspace::{
        Initialization, Mode, Options, digest,
        git::Repo,
        initialize, invalid, is_not_found, layout, leaf,
        lifecycle::{RecordError, RecordState, check_activity_locks, now_ms},
        mkdir, parent, preflight_volume_capacity,
        profiles::{self, Transfer},
        same,
    },
};
use std::{collections::BTreeMap, path::Path};

pub(in crate::workspace) fn create_baseline(
    engine: &Engine,
    o: &BaselineCreateOptions,
) -> Result<Baseline> {
    if o.dry_run {
        return create_baseline_inner(engine, o);
    }
    let collector = crate::stats::OperationCollector::start("baseline.create");
    let res = create_baseline_inner(engine, o);
    collector.finish_result(&res, |c, bl| {
        c.set_project_key(&bl.project);
        c.set_sample_volume_path(&bl.path, false);
        c.set_modes(
            Some(bl.requested_mode.as_str()),
            Some(bl.actual_mode.as_str()),
        );
        let mut logical = 0u64;
        let mut cloned = 0u64;
        let mut written = 0u64;
        for t in &bl.transfers {
            if let Some(a) = &t.actual {
                logical = logical.saturating_add(a.logical_bytes);
                cloned = cloned.saturating_add(a.cloned_bytes);
                written = written.saturating_add(a.written_bytes);
            }
        }
        c.set_bytes(Some(logical), Some(cloned), Some(written));
    });
    res
}

fn create_baseline_inner(engine: &Engine, o: &BaselineCreateOptions) -> Result<Baseline> {
    o.cancel.check()?;
    let repo = Repo::load(&Options {
        repo: o.repo.clone(),
        from: o.from.clone(),
        ..Options::default()
    })?;
    let info = layout(&repo.main, None)?;
    same(&repo.path, &info.volume)?;
    create_baseline_with_layout(engine, &repo, info, o, true)
}

pub(in crate::workspace) fn create_baseline_with_layout(
    engine: &Engine,
    repo: &Repo,
    info: Initialization,
    o: &BaselineCreateOptions,
    require_managed_init: bool,
) -> Result<Baseline> {
    o.cancel.check()?;
    if o.mode == Mode::Standard {
        return Err(invalid(
            "Baseline 不能使用 standard 模式，请选择 lightweight、cached-copy 或 auto",
        ));
    }
    if !o.source_stable {
        return Err(invalid(
            "创建 Baseline 必须通过 --source-stable 确认来源工作树已停写且产物兼容",
        ));
    }
    let src = local(o.source.as_deref().unwrap_or(&o.repo))?;
    same(&src, &info.volume)?;
    repo.check_source(&src)?;

    let uid = operation_id();
    let short = &digest(&uid)[..12];
    let label = o.name.as_deref().unwrap_or("bl");
    name(label)?;
    let dir = format!("{label}-{short}");
    name(&dir)?;
    let project_dir = info.root.join("baselines").join(&repo.key);
    let path = project_dir.join(&dir);

    let mut warnings = vec![];
    let mut projects = profiles::discover(repo)?;
    let mut tasks = o.tasks.clone();
    let parsed = profiles::parse_full_config(repo, o.trust_config, &mut tasks, &mut warnings)?;
    if parsed.loaded && !parsed.profiles.is_empty() {
        projects.retain(|p| parsed.project_enabled(p));
    }
    tasks.sort();
    tasks.dedup();
    if tasks.is_empty() {
        return Err(invalid(
            "创建 Baseline 须通过 --task 指定任务或信任项目默认任务",
        ));
    }

    let cfg = &parsed.tasks;
    let selections = profiles::resolve_selections(&projects, cfg, &tasks)?;
    let mut transfers = vec![];
    let mut build_facts_map = BTreeMap::new();
    for (task, p, spec) in selections {
        o.cancel.check()?;
        if p.kind == "ambiguous" {
            return Err(
                Error::new("AMBIGUOUS_MANAGER", "plan", "包管理器声明与锁文件冲突").at(&p.root),
            );
        }
        let needed = spec.is_some_and(|t| t.required);
        let paths = profiles::task_inherit_paths(p, spec);
        if paths.is_empty() {
            if needed {
                return Err(invalid("必要任务缺少可继承项"));
            }
            warnings.push(format!("任务 {task} 暂无可捕获的受控缓存路径，已跳过"));
            continue;
        }
        let full_outputs: Vec<String> = paths
            .iter()
            .map(|rel| profiles::join(&p.root, rel))
            .collect();
        let activities = profiles::effective_activities(p, spec);
        if !activities.is_empty() {
            check_activity_locks(&src, &full_outputs, &activities, &o.cancel)?;
        }
        let excludes = parsed.excludes_for_task(spec);
        let mut task_captured = vec![];
        for rel in paths {
            let rel_path = profiles::join(&p.root, &rel);
            if !profiles::check_entry_with_excludes(Path::new(&rel_path), &excludes)?
                || !profiles::candidate_for_task(p, &rel, repo, spec)
            {
                if needed || spec.is_some() {
                    return Err(Error::new(
                        "INCOMPATIBLE_CACHE",
                        "plan",
                        "未支持的产物、路径被排除或缺少受控锁文件",
                    )
                    .at(&rel_path));
                }
                warnings.push(format!("路径 {rel_path} 缺少受控锁文件或不受支持，已跳过"));
                continue;
            }
            let allow_hl = profiles::allow_cargo_internal_hardlinks(p, &rel);
            profiles::conflict(&rel_path, &repo.files)?;
            if let Some(existing) = transfers
                .iter_mut()
                .find(|t: &&mut Transfer| t.path == rel_path)
            {
                if existing.excludes() != excludes.as_slice() {
                    return Err(Error::new(
                        "PATH_CONFLICT",
                        "plan",
                        "同一缓存路径被多个任务指定了不同的排除规则",
                    )
                    .at(&rel_path));
                }
                if existing.allow_internal_hardlinks() != allow_hl {
                    return Err(Error::new(
                        "PATH_CONFLICT",
                        "plan",
                        "同一缓存路径被多个任务指定了冲突的硬链接策略",
                    )
                    .at(&rel_path));
                }
                existing.tasks.push(task.clone());
                existing.pnpm_restore |= p.kind == "pnpm";
                task_captured.push(rel_path);
                continue;
            }
            let existing_paths: Vec<_> = transfers.iter().map(|t| t.path.clone()).collect();
            profiles::conflict(&rel_path, &existing_paths)?;
            let from = src.join(&rel_path);
            match Chain::open(&from) {
                Err(e) if !needed && is_not_found(&e) => {
                    warnings.push(format!("来源缺少可选缓存 {rel_path}，已跳过"));
                    continue;
                }
                Err(e) => return Err(e),
                Ok(pin) => {
                    if capabilities(pin.last())?.volume != info.volume {
                        return Err(
                            Error::new("VOLUME_MISMATCH", "plan", "缓存不在项目所在卷").at(&from)
                        );
                    }
                    if !pin.last().metadata()?.is_dir() {
                        return Err(unsafe_path("缓存必须为目录").at(&from));
                    }
                }
            }
            let clone_mode = if o.mode == Mode::CachedCopy {
                CloneMode::Copy
            } else {
                CloneMode::Auto
            };
            let preview = src.join(format!(".yug-bl-preview-{uid}"));
            let filter = profiles::make_entry_filter(rel_path.clone(), excludes.clone());
            let mut req = o.request(engine, &from, &preview).mode(clone_mode);
            if p.kind == "pnpm" {
                req = req
                    .internal_junctions(src.clone(), path.clone())
                    .defer_external_junctions();
            }
            if allow_hl {
                req = req.allow_internal_hardlinks();
            }
            let filtered = req.filtered_detailed(filter, None)?;
            let (plan, signature) = (filtered.plan, filtered.signature);
            if plan.planned.logical_bytes == 0 {
                if needed {
                    return Err(
                        Error::new("INCOMPATIBLE_CACHE", "plan", "必要缓存为空").at(&rel_path)
                    );
                }
                warnings.push(format!("缓存 {rel_path} 为空，已跳过"));
                continue;
            }
            task_captured.push(rel_path.clone());
            transfers.push(
                Transfer::new(vec![task.clone()], from, rel_path, plan, signature)
                    .with_pnpm_restore(p.kind == "pnpm")
                    .with_excludes(excludes.clone())
                    .with_activities(activities.clone())
                    .with_internal_hardlinks(allow_hl),
            );
        }
        if !task_captured.is_empty() {
            let facts = profiles::build_facts::collect_facts(repo, p, spec, &task_captured)?;
            build_facts_map.insert(task, facts);
        }
    }

    if transfers.is_empty() {
        return Err(Error::new(
            "INCOMPATIBLE_CACHE",
            "plan",
            "选定任务无可捕获的有效缓存",
        ));
    }

    // 与 workspace create 保持一致：受信任配置允许收紧 allow_data_copy，不能放宽。
    let effective_allow_copy = o.allow_copy && parsed.storage.allow_data_copy.unwrap_or(true);
    let shared = transfers.iter().any(|t| t.plan.planned.cloned_bytes > 0);
    let actual_mode = match o.mode {
        Mode::CachedCopy if parsed.storage.allow_data_copy == Some(false) => {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "plan",
                "项目配置已禁止普通数据复制（storage.allow_data_copy = false）",
            ));
        }
        Mode::CachedCopy => Mode::CachedCopy,
        _ if shared => Mode::Lightweight,
        Mode::Auto if effective_allow_copy => {
            warnings.push("无可共享整簇，按显式授权改用 CachedCopy 捕获 Baseline".into());
            Mode::CachedCopy
        }
        _ => {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "plan",
                "选定任务无可共享整簇（如确需复制请加 --allow-copy 或 --mode cached-copy）",
            ));
        }
    };

    let cache_profile = mode_label(actual_mode);
    for facts in build_facts_map.values_mut() {
        facts.cache_profile = Some(cache_profile.to_owned());
    }

    let mut bl = Baseline {
        baseline_id: uid,
        name: o.name.clone().unwrap_or(dir),
        path,
        project: repo.key.clone(),
        repo: repo.path.clone(),
        commit: repo.oid.clone(),
        management: info,
        requested_mode: o.mode,
        actual_mode,
        projects,
        tasks,
        transfers,
        entries: vec![],
        build_facts: build_facts_map.clone(),
        readonly_protected: false,
        immutability_mode: BASELINE_IMMUTABILITY_MODE,
        source_stability_note: BASELINE_SOURCE_STABILITY_NOTE,
        warnings,
        directory_created: false,
        ready: false,
    };

    o.cancel.check()?;
    preflight_volume_capacity(&repo.main, &bl.transfers, o.dry_run, &mut bl.warnings)?;
    if o.dry_run {
        return Ok(bl);
    }

    let mut records_pin: Option<Chain> = None;
    let mut saved_record: Option<BaselineRecord> = None;
    let mut _lock: Option<BaselineLock> = None;

    let result = (|| -> Result<()> {
        if require_managed_init {
            let _root = initialize(&mut bl.management)?;
        }
        o.cancel.check()?;
        let records = mkdir(&bl.management.root.join("baseline-records"), false)?;
        let lock =
            BaselineLock::try_exclusive(records.last(), &bl.baseline_id)?.ok_or_else(|| {
                Error::new("BASELINE_IN_USE", "lock", "Baseline 标识正被其他操作占用")
            })?;
        _lock = Some(lock);
        let _dirs = (
            mkdir(parent(&project_dir)?, false)?,
            mkdir(&project_dir, false)?,
        );
        let dst = mkdir(&bl.path, true)?;
        let bl_root_final = final_path(dst.last())?;
        bl.directory_created = true;
        let ts = now_ms();
        let mut rec = BaselineRecord {
            version: 1,
            baseline_id: bl.baseline_id.clone(),
            name: Some(bl.name.clone()),
            path: bl.path.clone(),
            id: id(dst.last())?,
            project: bl.project.clone(),
            repo: bl.repo.clone(),
            main_repo: repo.main.clone(),
            commit: bl.commit.clone(),
            tasks: bl.tasks.clone(),
            requested_mode: Some(bl.requested_mode),
            actual_mode: Some(bl.actual_mode),
            state: RecordState::Creating,
            entries: vec![],
            build_facts: build_facts_map,
            readonly_protected: false,
            immutability_mode: Some(BASELINE_IMMUTABILITY_MODE.to_owned()),
            source_stability_note: Some(BASELINE_SOURCE_STABILITY_NOTE.to_owned()),
            created_at_ms: Some(ts),
            updated_at_ms: Some(ts),
            last_error: None,
        };
        save_baseline_record(records.last(), &rec, false)?;
        records_pin = Some(records);
        saved_record = Some(rec.clone());

        for t in &mut bl.transfers {
            o.cancel.check()?;
            let target = bl.path.join(&t.path);
            let mut cursor = bl.path.clone();
            if let Some(rel_parent) = Path::new(&t.path).parent() {
                for component in rel_parent.iter() {
                    cursor.push(component);
                    mkdir(&cursor, false)?;
                }
            }
            let pin = same(parent(&target)?, &bl.management.volume)?;
            if !pin.ids.contains(&rec.id) {
                return Err(unsafe_path("Baseline 目标逃逸"));
            }
            absent(pin.last(), leaf(&target)?)?;

            if !t.activities().is_empty() {
                check_activity_locks(
                    &src,
                    std::slice::from_ref(&t.path),
                    t.activities(),
                    &o.cancel,
                )?;
            }
            let req_mode = if bl.actual_mode == Mode::CachedCopy {
                CloneMode::Copy
            } else {
                t.plan.requested_mode
            };
            let filter = profiles::make_entry_filter(t.path.clone(), t.excludes().to_vec());
            let mut req = o.request(engine, &t.source, &target).mode(req_mode);
            if t.pnpm_restore {
                req = req
                    .internal_junctions(src.clone(), bl.path.clone())
                    .defer_external_junctions();
            }
            if t.allow_internal_hardlinks() {
                req = req.allow_internal_hardlinks();
            }
            let executed = req.filtered_detailed(filter, Some(t.signature()))?;
            let counts = executed.actual.clone().unwrap_or_default();
            t.plan = executed.plan;
            t.actual = executed.actual;
            let workspace_junctions: Vec<(String, String)> = executed
                .junctions
                .into_iter()
                .filter(|j| j.external_to_src)
                .map(|j| (j.path, j.target_rel))
                .collect();
            if t.pnpm_restore {
                profiles::pnpm::rebase_metadata(&src, &bl.path, &t.path)?;
            }
            let entry_pin = same(&target, &bl.management.volume)?;
            if !entry_pin.ids.contains(&rec.id) {
                return Err(unsafe_path("Baseline 缓存条目逃逸"));
            }
            let entry_id = id(entry_pin.last())?;
            // 1) 为已冻结基线内的普通文件设置 OS 只读属性（防普通误写，不替代 OS 权限隔离）。
            protect_entry_readonly(entry_pin.last(), &entry_id, &o.cancel)?;
            // 2) 锚定已冻结受管目录自身的树元数据签名（包含只读属性与目标 File ID）。
            let frozen_preview = bl.path.join(format!(".yug-bl-seal-{}", bl.baseline_id));
            let seal_filter = profiles::make_entry_filter(t.path.clone(), t.excludes().to_vec());
            let mut seal_req = o
                .request(engine, &target, &frozen_preview)
                .mode(CloneMode::Auto);
            if t.pnpm_restore {
                seal_req = seal_req.internal_junctions(bl.path.clone(), bl.path.clone());
            }
            let (_, frozen_sig, _) = seal_req.filtered(seal_filter, None)?;
            // 3) 计算流式 SHA-256 树内容完整性摘要（用于检出同大小同时间戳的内容篡改）。
            let tree_digest = compute_entry_content_digest(
                entry_pin.last(),
                &entry_id,
                &bl_root_final,
                t.pnpm_restore,
                &o.cancel,
            )?;
            let entry = BaselineEntry {
                tasks: t.tasks.clone(),
                path: t.path.clone(),
                id: entry_id,
                signature: frozen_sig,
                content_digest: Some(tree_digest.digest),
                file_count: Some(tree_digest.file_count),
                logical_bytes: counts.logical_bytes,
                cloned_bytes: counts.cloned_bytes,
                written_bytes: counts.written_bytes,
                workspace_junctions,
            };
            bl.entries.push(entry.clone());
            rec.entries.push(entry);
        }

        // 发布前复核源活跃构建锁与工作树稳定性。
        for t in &bl.transfers {
            if !t.activities().is_empty() {
                check_activity_locks(
                    &src,
                    std::slice::from_ref(&t.path),
                    t.activities(),
                    &o.cancel,
                )?;
            }
        }
        repo.check_source(&src)?;
        rec.readonly_protected = true;
        rec.state = RecordState::Ready;
        rec.updated_at_ms = Some(now_ms());
        let rec_dir = records_pin
            .as_ref()
            .ok_or_else(|| Error::new("INTERNAL_ERROR", "publish", "缺少 Baseline 记录目录句柄"))?
            .last();
        save_baseline_record(rec_dir, &rec, true)?;
        saved_record = Some(rec);
        bl.readonly_protected = true;
        bl.ready = true;
        Ok(())
    })();

    if let Err(mut e) = result {
        if let (Some(records), Some(mut rec)) = (records_pin.as_ref(), saved_record) {
            rec.entries = bl.entries.clone();
            rec.state = if e.code == "CANCELLED" {
                RecordState::Cancelled
            } else {
                RecordState::Failed
            };
            rec.updated_at_ms = Some(now_ms());
            rec.last_error = Some(RecordError::from(&e));
            if let Err(update_err) = save_baseline_record(records.last(), &rec, true) {
                bl.warnings.push(format!(
                    "未能回写失败状态到 Baseline 记录：{}",
                    update_err.message
                ));
            }
        }
        let details = e.data.take();
        e.data = Some(Box::new(
            serde_json::json!({"baseline":bl,"failure":details}),
        ));
        return Err(e);
    }

    Ok(bl)
}
