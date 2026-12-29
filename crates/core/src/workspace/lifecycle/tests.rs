use super::{
    super::{
        git::{self, RepoRef},
        *,
    },
    inspect::{info_in_root, list_in_root},
    lease::{LeaseRecord, ensure_lease_dir},
    recovery::recover_in_root,
    remove::{RemoveTestHooks, remove_in_root, remove_in_root_inner},
    *,
};
use std::{
    collections::BTreeMap,
    fs,
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

fn test_git(p: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(p)
        .env_clear()
        .envs(
            std::env::vars_os()
                .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
        )
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@localhost",
            "-c",
            "core.hooksPath=NUL",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn uid(prefix: &str) -> String {
    format!("{prefix}-{}", operation_id())
}

fn create_junction(link: &Path, dst: &Path) {
    let mk = Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            link.to_str().unwrap(),
            dst.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(mk.status.success(), "mklink /J {} failed", link.display());
}

struct HeldWorkspaceLock {
    tx_stop: Option<mpsc::Sender<()>>,
    holder: Option<thread::JoinHandle<()>>,
}

impl HeldWorkspaceLock {
    fn acquire(workspace_id: &str) -> Self {
        let ws_id = workspace_id.to_owned();
        let (tx_ready, rx_ready) = mpsc::channel();
        let (tx_stop, rx_stop) = mpsc::channel();
        let holder = thread::spawn(move || {
            let _lock = WorkspaceLock::try_acquire(&ws_id).unwrap().unwrap();
            tx_ready.send(()).unwrap();
            let _ = rx_stop.recv();
        });
        rx_ready.recv().unwrap();
        Self {
            tx_stop: Some(tx_stop),
            holder: Some(holder),
        }
    }

    fn release(mut self) {
        if let Some(tx) = self.tx_stop.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.holder.take() {
            handle.join().unwrap();
        }
    }
}

impl Drop for HeldWorkspaceLock {
    fn drop(&mut self) {
        if let Some(tx) = self.tx_stop.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.holder.take() {
            let _ = handle.join();
        }
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    root: PathBuf,
    records: PathBuf,
    volume: String,
    project_key: String,
    head: String,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = local(temp.path()).unwrap();
        let repo = base.join("repo");
        let root = base.join("mgmt");
        let records = root.join("records");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&records).unwrap();
        test_git(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-qm", "init"]);
        let head = test_git(&repo, &["rev-parse", "HEAD"]);
        let info = RepoRef::load(&repo).unwrap();
        let volume = capabilities(Chain::open(&repo).unwrap().last())
            .unwrap()
            .volume;
        Self {
            _temp: temp,
            repo,
            root,
            records,
            volume,
            project_key: info.key,
            head,
        }
    }

    fn project_dir(&self) -> PathBuf {
        self.root.join("workspaces").join(&self.project_key)
    }

    fn commit_gitignore(&mut self, content: &str, msg: &str) {
        fs::write(self.repo.join(".gitignore"), content).unwrap();
        test_git(&self.repo, &["add", ".gitignore"]);
        test_git(&self.repo, &["commit", "-qm", msg]);
        self.head = test_git(&self.repo, &["rev-parse", "HEAD"]);
    }

    fn save_record(&self, rec: &WorkspaceRecord, overwrite: bool) {
        let pin = Chain::open(&self.records).unwrap();
        save_record(pin.last(), rec, overwrite).unwrap();
    }

    fn add_worktree(
        &self,
        ws_id: &str,
        ws_name: &str,
        new_branch: Option<&str>,
        state: Option<RecordState>,
    ) -> WorkspaceRecord {
        let project_dir = self.project_dir();
        fs::create_dir_all(&project_dir).unwrap();
        let dst = project_dir.join(format!("{ws_name}-{ws_id}"));
        let mut args = vec!["worktree", "add"];
        if let Some(b) = new_branch {
            args.extend(["-b", b]);
        } else {
            args.push("--detach");
        }
        args.extend(["--", dst.to_str().unwrap(), &self.head]);
        test_git(&self.repo, &args);
        let dir_id = id(Chain::open(&dst).unwrap().last()).unwrap();
        let rec = WorkspaceRecord {
            version: 1,
            workspace_id: ws_id.into(),
            name: Some(ws_name.into()),
            path: dst,
            id: dir_id,
            project: Some(self.project_key.clone()),
            repo: self.repo.clone(),
            main_repo: Some(self.repo.clone()),
            commit: self.head.clone(),
            branch: new_branch.map(str::to_owned),
            branch_created: new_branch.is_some(),
            requested_mode: Some(Mode::Standard),
            actual_mode: Some(Mode::Standard),
            clone_supported: Some(false),
            clone_verified: Some(false),
            cloned_bytes: Some(0),
            copied_bytes: Some(0),
            baseline_id: None,
            state,
            directory_created: true,
            workspace_created: true,
            source_ready: true,
            cache_complete: false,
            created_at_ms: Some(now_ms()),
            updated_at_ms: Some(now_ms()),
            last_error: None,
            managed_cache_paths: vec![],
            managed_cache_ids: BTreeMap::new(),
            is_git_repo: true,
            derive_source: None,
            snapshot_id: None,
            source_path: None,
            stats_summary: None,
        };
        self.save_record(&rec, false);
        rec
    }

    fn register_raw_dir(
        &self,
        ws_id: &str,
        ws_name: &str,
        dir: &Path,
        project: &str,
        state: Option<RecordState>,
    ) -> WorkspaceRecord {
        fs::create_dir_all(dir).unwrap();
        let rec = WorkspaceRecord {
            version: 1,
            workspace_id: ws_id.into(),
            name: Some(ws_name.into()),
            path: dir.to_path_buf(),
            id: id(Chain::open(dir).unwrap().last()).unwrap(),
            project: Some(project.into()),
            repo: self.repo.clone(),
            main_repo: Some(self.repo.clone()),
            commit: self.head.clone(),
            branch: None,
            branch_created: false,
            requested_mode: Some(Mode::Standard),
            actual_mode: Some(Mode::Standard),
            clone_supported: Some(false),
            clone_verified: Some(false),
            cloned_bytes: Some(0),
            copied_bytes: Some(0),
            baseline_id: None,
            state,
            directory_created: true,
            workspace_created: false,
            source_ready: false,
            cache_complete: false,
            created_at_ms: Some(now_ms()),
            updated_at_ms: Some(now_ms()),
            last_error: None,
            managed_cache_paths: vec![],
            managed_cache_ids: BTreeMap::new(),
            is_git_repo: true,
            derive_source: None,
            snapshot_id: None,
            source_path: None,
            stats_summary: None,
        };
        self.save_record(&rec, false);
        rec
    }

    fn list(&self) -> Result<WorkspaceList> {
        list_in_root(&self.root, &self.volume, Some(&self.project_key), None)
    }

    fn info(&self, target: &str) -> Result<WorkspaceInfo> {
        info_in_root(&self.root, &self.volume, Some(&self.project_key), target)
    }

    fn remove_opts(&self, target: &str) -> RemoveOptions {
        RemoveOptions {
            repo: self.repo.clone(),
            target: target.into(),
            all: false,
            force: false,
            delete_branch: false,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }

    fn remove_with(&self, opts: &RemoveOptions) -> Result<RemoveResult> {
        remove_in_root(&self.root, &self.volume, Some(&self.project_key), opts)
    }

    fn remove_safe(&self, target: &str) -> Result<RemoveResult> {
        self.remove_with(&self.remove_opts(target))
    }

    fn remove_force(&self, target: &str) -> Result<RemoveResult> {
        let mut opts = self.remove_opts(target);
        opts.force = true;
        self.remove_with(&opts)
    }

    fn remove_with_hooks(
        &self,
        opts: &RemoveOptions,
        hooks: &RemoveTestHooks<'_>,
    ) -> Result<RemoveResult> {
        remove_in_root_inner(
            &self.root,
            &self.volume,
            Some(&self.project_key),
            opts,
            hooks,
        )
    }

    fn recover_opts(&self) -> RecoverOptions {
        RecoverOptions {
            repo: self.repo.clone(),
            target: None,
            all: false,
            force: false,
            dry_run: false,
            cancel: CancelToken::default(),
        }
    }

    fn recover_with(&self, opts: &RecoverOptions) -> Result<RecoverReport> {
        recover_in_root(
            &self.root,
            &self.volume,
            Some(&self.project_key),
            None,
            opts,
        )
    }
}

#[test]
fn record_atomic_replace_and_legacy_m2_compat() {
    let fx = Fixture::new();
    let rec = fx.add_worktree("ws-legacy", "legacy", None, Some(RecordState::Creating));

    // 原子覆盖更新为 Ready
    let mut updated = rec.clone();
    updated.state = Some(RecordState::Ready);
    fx.save_record(&updated, true);
    let left: Vec<_> = fs::read_dir(&fx.records)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, vec!["ws-legacy.json"]);

    // 写入旧版 M2 精简格式记录（无 state / project / mainRepo 字段）
    let old_dir = fx.project_dir().join("old-m2");
    test_git(
        &fx.repo,
        &[
            "worktree",
            "add",
            "--detach",
            "--",
            old_dir.to_str().unwrap(),
            &fx.head,
        ],
    );
    let old_id = id(Chain::open(&old_dir).unwrap().last()).unwrap();
    fs::write(
        fx.records.join("ws-old.json"),
        serde_json::to_vec(&serde_json::json!({
            "path": old_dir,
            "workspaceId": "ws-old",
            "id": old_id,
            "repo": fx.repo,
            "commit": fx.head,
        }))
        .unwrap(),
    )
    .unwrap();

    // 损坏记录不应影响其他正常记录列出
    fs::write(fx.records.join("broken.json"), b"{bad-json").unwrap();

    let listed = fx.list().unwrap();
    assert_eq!(listed.workspaces.len(), 2);
    assert_eq!(listed.errors.len(), 1);
    let old_info = listed
        .workspaces
        .iter()
        .find(|w| w.workspace_id == "ws-old")
        .unwrap();
    assert_eq!(old_info.status, WorkspaceStatus::Ready);
    assert_eq!(old_info.project.as_deref(), Some(fx.project_key.as_str()));
    assert_eq!(old_info.record_state, None);

    // 查询已损坏记录时直接返回记录损坏错误而非误导性的未找到
    let corrupt = fx.info("broken").unwrap_err();
    assert_eq!(corrupt.code, "PATH_UNSAFE");
}

#[test]
fn lifecycle_list_info_remove_and_junction_safety() {
    let fx = Fixture::new();
    let ws1 = fx.add_worktree("ws-1", "dup", Some("feat/one"), Some(RecordState::Ready));
    let ws2 = fx.add_worktree("ws-2", "dup", Some("feat/two"), Some(RecordState::Ready));

    // 同名目标必须报歧义，不能猜
    let amb = fx.info("dup").unwrap_err();
    assert_eq!(amb.code, "AMBIGUOUS_TARGET");
    let missing = fx.info("nope").unwrap_err();
    assert_eq!(missing.code, "WORKSPACE_NOT_FOUND");

    // 按路径和 ID 都能精准定位
    let by_path = fx.info(ws1.path.to_str().unwrap()).unwrap();
    assert_eq!(by_path.workspace_id, "ws-1");
    assert_eq!(by_path.actual_branch.as_deref(), Some("feat/one"));
    assert_eq!(by_path.dirty, Some(false));

    // 在 ws1 内放一个只读文件和一个指向外部目录的 Junction，确保删除时绝不破坏外部目标
    let external = fx._temp.path().join("external-keep");
    fs::create_dir(&external).unwrap();
    fs::write(external.join("precious.txt"), "do-not-delete").unwrap();
    let ro = ws1.path.join("readonly.txt");
    fs::write(&ro, "ro").unwrap();
    let mut perms = fs::metadata(&ro).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&ro, perms).unwrap();
    create_junction(&ws1.path.join("ext-link"), &external);

    // 脏工作树默认拒绝删除
    let err = fx.remove_safe("ws-1").unwrap_err();
    assert_eq!(err.code, "DIRTY_WORKSPACE");
    assert!(ws1.path.exists());

    // 锁定 worktree 后，dry-run 配合 force 可通过且不修改现场
    test_git(&fx.repo, &["worktree", "lock", ws1.path.to_str().unwrap()]);
    let locked_err = fx.remove_safe("ws-1").unwrap_err();
    assert_eq!(locked_err.code, "WORKSPACE_LOCKED");

    let mut dry_opts = fx.remove_opts("ws-1");
    dry_opts.force = true;
    dry_opts.delete_branch = true;
    dry_opts.dry_run = true;
    let dry = fx.remove_with(&dry_opts).unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.branch_deleted.as_deref(), Some("feat/one"));
    assert!(ws1.path.exists());

    // 真正删除：ws1 消失、分支删掉、记录删掉、外部 Junction 目标完好、ws2 不受影响
    let mut rm_opts = fx.remove_opts("ws-1");
    rm_opts.force = true;
    rm_opts.delete_branch = true;
    let removed = fx.remove_with(&rm_opts).unwrap();
    assert!(removed.directory_removed);
    assert!(removed.git_unregistered);
    assert!(removed.record_removed);
    assert_eq!(removed.branch_deleted.as_deref(), Some("feat/one"));
    assert!(!ws1.path.exists());
    assert!(!fx.records.join("ws-1.json").exists());
    assert_eq!(
        fs::read_to_string(external.join("precious.txt")).unwrap(),
        "do-not-delete"
    );
    assert!(git::branch_head(&fx.repo, "feat/one").unwrap().is_none());
    assert!(ws2.path.exists());
    assert_eq!(git::list_worktrees(&fx.repo).unwrap().len(), 2);
}

#[test]
fn lifecycle_security_identity_mismatch_and_active_lock() {
    let fx = Fixture::new();
    let replaced = fx.add_worktree("ws-replaced", "rep", None, Some(RecordState::Failed));
    let active_ws = fx.add_worktree("ws-active", "act", None, Some(RecordState::Creating));

    // 把 replaced 目录移除并在同路径新建一个不同身份目录
    test_git(
        &fx.repo,
        &[
            "worktree",
            "remove",
            "--force",
            replaced.path.to_str().unwrap(),
        ],
    );
    fs::create_dir(&replaced.path).unwrap();
    fs::write(replaced.path.join("foreign.txt"), "keep").unwrap();

    let rep_info = fx.info("ws-replaced").unwrap();
    assert_eq!(rep_info.status, WorkspaceStatus::IdentityMismatch);
    assert!(!rep_info.recoverable);

    // 即使加 --force，也绝不删除身份被替换的目录
    let denied = fx.remove_force("ws-replaced").unwrap_err();
    assert_eq!(denied.code, "PATH_UNSAFE");
    assert_eq!(
        fs::read_to_string(replaced.path.join("foreign.txt")).unwrap(),
        "keep"
    );

    // 另一个线程持有 ws-active 锁，模拟并发创建中
    let held = HeldWorkspaceLock::acquire("ws-active");

    let act_info = fx.info("ws-active").unwrap();
    assert_eq!(act_info.status, WorkspaceStatus::InProgress);
    assert!(act_info.active);

    let busy_rm = fx.remove_force("ws-active").unwrap_err();
    assert_eq!(busy_rm.code, "WORKSPACE_IN_USE");

    // 批量 recover 必须同时跳过活跃和身份不符项，不误删任何目录
    let report = fx.recover_with(&fx.recover_opts()).unwrap();
    assert_eq!(report.recovered, 0);
    assert_eq!(report.skipped, 2);
    assert!(active_ws.path.exists());
    assert!(replaced.path.join("foreign.txt").exists());

    held.release();
}

#[test]
fn lifecycle_recover_interrupted_missing_and_branch_protection() {
    let fx = Fixture::new();
    let ready = fx.add_worktree("ws-ready", "ready", None, Some(RecordState::Ready));
    let clean_cancelled = fx.add_worktree(
        "ws-cancel",
        "cancel",
        Some("temp/clean"),
        Some(RecordState::Cancelled),
    );
    let advanced = fx.add_worktree(
        "ws-adv",
        "adv",
        Some("temp/advanced"),
        Some(RecordState::Failed),
    );
    // 让 temp/advanced 产生一个新提交，验证 recover 不会删掉有新提交的分支
    fs::write(advanced.path.join("new.txt"), "work").unwrap();
    test_git(&advanced.path, &["add", "new.txt"]);
    test_git(&advanced.path, &["commit", "-qm", "progress"]);

    let dirty_crashed = fx.add_worktree("ws-dirty", "dirty", None, Some(RecordState::Creating));
    fs::write(dirty_crashed.path.join("untracked.txt"), "wip").unwrap();

    let missing = fx.add_worktree("ws-missing", "gone", None, Some(RecordState::Ready));
    fs::remove_dir_all(&missing.path).unwrap();

    // Removing 状态中断（原本已就绪后在移除中途崩溃）：recover 应收尾清理，但不应误删关联分支
    let removing = fx.add_worktree(
        "ws-removing",
        "rm-crash",
        Some("keep/removing-branch"),
        Some(RecordState::Removing),
    );

    // dry-run 预览不改变现场
    let mut plan_opts = fx.recover_opts();
    plan_opts.dry_run = true;
    let plan = fx.recover_with(&plan_opts).unwrap();
    assert_eq!(plan.recovered, 4);
    assert_eq!(plan.skipped, 1); // dirty_crashed
    assert!(clean_cancelled.path.exists());

    // 正式 recover（不带 --force）
    let run = fx.recover_with(&fx.recover_opts()).unwrap();
    assert_eq!(run.recovered, 4);
    assert_eq!(run.skipped, 1);
    assert_eq!(run.failed, 0);

    // Ready 完好无损
    assert!(ready.path.exists());
    assert!(fx.records.join("ws-ready.json").exists());

    // Cancelled（空壳新建分支）连目录、记录、分支一起清理
    assert!(!clean_cancelled.path.exists());
    assert!(!fx.records.join("ws-cancel.json").exists());
    assert!(git::branch_head(&fx.repo, "temp/clean").unwrap().is_none());

    // Failed（有新提交的分支）目录与记录清理，但分支保留！
    assert!(!advanced.path.exists());
    assert!(!fx.records.join("ws-adv.json").exists());
    assert!(
        git::branch_head(&fx.repo, "temp/advanced")
            .unwrap()
            .is_some()
    );

    // Removing 中断收尾后目录与记录已清理，分支必须保留
    assert!(!removing.path.exists());
    assert!(!fx.records.join("ws-removing.json").exists());
    assert!(
        git::branch_head(&fx.repo, "keep/removing-branch")
            .unwrap()
            .is_some()
    );

    // Missing 记录与失效 Git 登记已清理
    assert!(!fx.records.join("ws-missing.json").exists());

    // 脏崩溃工作空间在无 --force 时被保护跳过，加 --force 后清理
    assert!(dirty_crashed.path.exists());
    let mut forced_opts = fx.recover_opts();
    forced_opts.target = Some("ws-dirty".into());
    forced_opts.force = true;
    let forced = fx.recover_with(&forced_opts).unwrap();
    assert_eq!(forced.recovered, 1);
    assert!(!dirty_crashed.path.exists());
    assert!(!fx.records.join("ws-dirty.json").exists());
}

#[test]
fn deletion_isolation_nested_workspaces_blocked_even_with_force() {
    let fx = Fixture::new();
    let outer = fx.add_worktree("ws-outer", "outer", None, Some(RecordState::Ready));
    let sentinel = fx._temp.path().join("sentinel.txt");
    fs::write(&sentinel, "intact").unwrap();

    // 在外层工作空间内部嵌套登记另一个跨项目工作空间记录
    let inner_dir = outer.path.join("nested").join("ws-inner");
    fx.register_raw_dir(
        "ws-inner",
        "inner",
        &inner_dir,
        "other-project-key",
        Some(RecordState::Ready),
    );
    fs::write(inner_dir.join("inner.txt"), "precious-inner").unwrap();

    // 即使仅按项目 A 过滤（不传 --all）且带上 --force，删除外层工作空间仍须硬阻断
    for (force, dry_run) in [(false, false), (true, false), (true, true)] {
        let mut opts = fx.remove_opts("ws-outer");
        opts.force = force;
        opts.dry_run = dry_run;
        let err = fx.remove_with(&opts).unwrap_err();
        assert_eq!(err.code, "PATH_UNSAFE");
    }

    // 反向删除被嵌套的内层工作空间同样必须阻断
    let mut inner_opts = fx.remove_opts("ws-inner");
    inner_opts.all = true;
    inner_opts.force = true;
    let inner_err = remove_in_root(&fx.root, &fx.volume, None, &inner_opts).unwrap_err();
    assert_eq!(inner_err.code, "PATH_UNSAFE");

    // 即使外层状态变为 Failed，recover（定向或批量，即便加 --force）也不得绕过
    let mut failed_outer = outer.clone();
    failed_outer.state = Some(RecordState::Failed);
    fx.save_record(&failed_outer, true);

    let mut rec_opts = fx.recover_opts();
    rec_opts.target = Some("ws-outer".into());
    rec_opts.force = true;
    let rec_err = fx.recover_with(&rec_opts).unwrap_err();
    assert_eq!(rec_err.code, "PATH_UNSAFE");

    let mut batch_opts = fx.recover_opts();
    batch_opts.force = true;
    let batch = fx.recover_with(&batch_opts).unwrap();
    assert_eq!(batch.recovered, 0);
    assert_eq!(batch.skipped, 1);

    // 内外目录与外部哨兵完好无损
    assert!(outer.path.exists());
    assert_eq!(
        fs::read_to_string(inner_dir.join("inner.txt")).unwrap(),
        "precious-inner"
    );
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "intact");
}

#[test]
fn deletion_isolation_swapped_paths_and_rebuilt_identity_mismatch() {
    let fx = Fixture::new();
    let ws_a = fx.add_worktree("ws-a", "a", None, Some(RecordState::Failed));
    let ws_b = fx.add_worktree("ws-b", "b", None, Some(RecordState::Failed));
    let ws_rebuilt = fx.add_worktree("ws-rebuilt", "rebuilt", None, Some(RecordState::Ready));
    fs::write(ws_a.path.join("marker.txt"), "from-a").unwrap();
    fs::write(ws_b.path.join("marker.txt"), "from-b").unwrap();

    // 交换 ws_a 与 ws_b 目录位置
    let tmp_swap = fx.root.join("swap-tmp");
    fs::rename(&ws_a.path, &tmp_swap).unwrap();
    fs::rename(&ws_b.path, &ws_a.path).unwrap();
    fs::rename(&tmp_swap, &ws_b.path).unwrap();

    // 同名重建 ws_rebuilt
    test_git(
        &fx.repo,
        &[
            "worktree",
            "remove",
            "--force",
            ws_rebuilt.path.to_str().unwrap(),
        ],
    );
    fs::create_dir(&ws_rebuilt.path).unwrap();
    fs::write(ws_rebuilt.path.join("rebuilt.txt"), "new-owner").unwrap();

    for target in ["ws-a", "ws-b", "ws-rebuilt"] {
        let info = fx.info(target).unwrap();
        assert_eq!(info.status, WorkspaceStatus::IdentityMismatch);

        let rm_err = fx.remove_force(target).unwrap_err();
        assert_eq!(rm_err.code, "PATH_UNSAFE");

        let mut rec_opts = fx.recover_opts();
        rec_opts.target = Some(target.into());
        rec_opts.force = true;
        let rec_err = fx.recover_with(&rec_opts).unwrap_err();
        assert_eq!(rec_err.code, "PATH_UNSAFE");
    }

    // 批量 recover 全部保守跳过
    let mut batch_opts = fx.recover_opts();
    batch_opts.force = true;
    let report = fx.recover_with(&batch_opts).unwrap();
    assert_eq!(report.recovered, 0);
    assert_eq!(report.skipped, 3);
    assert_eq!(
        fs::read_to_string(ws_a.path.join("marker.txt")).unwrap(),
        "from-b"
    );
    assert_eq!(
        fs::read_to_string(ws_b.path.join("marker.txt")).unwrap(),
        "from-a"
    );
    assert_eq!(
        fs::read_to_string(ws_rebuilt.path.join("rebuilt.txt")).unwrap(),
        "new-owner"
    );
}

#[test]
fn deletion_isolation_nested_subdir_junction_does_not_escape() {
    let fx = Fixture::new();
    let target = fx.add_worktree("ws-junc", "junc", None, Some(RecordState::Ready));
    let neighbor = fx.add_worktree("ws-nbr", "nbr", None, Some(RecordState::Ready));
    fs::write(neighbor.path.join("nbr.txt"), "keep-neighbor").unwrap();

    let ext_sentinel = fx._temp.path().join("ext-sentinel");
    fs::create_dir_all(&ext_sentinel).unwrap();
    fs::write(ext_sentinel.join("secret.txt"), "keep-external").unwrap();

    let nested_sub = target.path.join("deep").join("sub");
    fs::create_dir_all(&nested_sub).unwrap();
    for (link_name, dst) in [
        ("link-ext", &ext_sentinel),
        ("link-nbr", &neighbor.path),
        ("link-repo", &fx.repo),
    ] {
        create_junction(&nested_sub.join(link_name), dst);
    }

    let res = fx.remove_force("ws-junc").unwrap();
    assert!(res.directory_removed);
    assert!(res.record_removed);
    assert!(!target.path.exists());
    assert_eq!(
        fs::read_to_string(ext_sentinel.join("secret.txt")).unwrap(),
        "keep-external"
    );
    assert_eq!(
        fs::read_to_string(neighbor.path.join("nbr.txt")).unwrap(),
        "keep-neighbor"
    );
    assert_eq!(
        fs::read_to_string(fx.repo.join("README.md")).unwrap(),
        "hello\n"
    );
}

#[test]
fn deletion_isolation_git_remove_failure_preserves_siblings_and_sentinels() {
    use std::os::windows::fs::OpenOptionsExt;

    let fx = Fixture::new();
    let failing = fx.add_worktree("ws-gitfail", "gitfail", None, Some(RecordState::Ready));
    let sibling = fx.add_worktree("ws-sibling", "sibling", None, Some(RecordState::Ready));
    fs::write(sibling.path.join("sibling.txt"), "sibling-intact").unwrap();

    let unregistered = fx.project_dir().join("unregistered-dir");
    fs::create_dir_all(&unregistered).unwrap();
    fs::write(unregistered.join("keep.txt"), "user-data").unwrap();

    // 定位该 worktree 在主仓 .git/worktrees 中的元数据目录，并以禁止删除的共享模式持有其 HEAD 文件句柄，
    // 使 git worktree remove 确定失败，验证不会扩大删除范围。
    let git_file = fs::read_to_string(failing.path.join(".git")).unwrap();
    let gitdir = git_file
        .trim()
        .strip_prefix("gitdir:")
        .unwrap()
        .trim()
        .to_owned();
    let head_lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // 仅 FILE_SHARE_READ，禁止删除，触发 git worktree remove 失败
        .open(Path::new(&gitdir).join("HEAD"))
        .unwrap();

    let res = fx.remove_force("ws-gitfail").unwrap();
    drop(head_lock);

    assert!(res.directory_removed);
    assert!(res.record_removed);
    assert!(
        res.warnings
            .iter()
            .any(|w| w.contains("Git 精确注销工作树失败"))
    );
    assert!(!failing.path.exists());
    // 其他工作空间、未登记目录与主仓完好无损
    assert_eq!(
        fs::read_to_string(sibling.path.join("sibling.txt")).unwrap(),
        "sibling-intact"
    );
    assert_eq!(
        fs::read_to_string(unregistered.join("keep.txt")).unwrap(),
        "user-data"
    );
    assert_eq!(
        fs::read_to_string(fx.repo.join("README.md")).unwrap(),
        "hello\n"
    );
    assert!(
        git::list_worktrees(&fx.repo)
            .unwrap()
            .iter()
            .any(|w| path_eq(&w.path, &sibling.path))
    );
}

#[test]
fn recover_cleans_orphan_yugfs_temp_when_idle_and_skips_when_active() {
    let fx = Fixture::new();
    let ready = fx.add_worktree("ws-ready-1", "ready", None, Some(RecordState::Ready));
    let project_dir = fx.project_dir();

    // 准备未知用户目录、同前缀用户目录（.yugfs-backup）、合法操作 ID 格式的孤立临时目录与临时文件
    let unknown_dir = project_dir.join("user-owned-dir");
    fs::create_dir_all(&unknown_dir).unwrap();
    fs::write(unknown_dir.join("notes.txt"), "do-not-touch").unwrap();

    let same_prefix_user = project_dir.join(".yugfs-backup");
    fs::create_dir_all(&same_prefix_user).unwrap();
    fs::write(same_prefix_user.join("backup.txt"), "keep-backup").unwrap();

    let ext_sentinel = fx._temp.path().join("orphan-sentinel");
    fs::create_dir_all(&ext_sentinel).unwrap();
    fs::write(ext_sentinel.join("keep.txt"), "safe").unwrap();

    let orphan_dir = project_dir.join(".yugfs-1a2b-18f43a2edfa0ccc4-1");
    fs::create_dir_all(orphan_dir.join("sub")).unwrap();
    fs::write(orphan_dir.join("sub/part.bin"), b"partial").unwrap();
    create_junction(&orphan_dir.join("ext-link"), &ext_sentinel);

    let orphan_file = project_dir.join(".yugfs-1a2b-18f43a2edfa0ccc4-2");
    fs::write(&orphan_file, b"tmp").unwrap();

    // 存在损坏记录时必须暂停孤立临时残留清理，避免保护名单缺失导致误删。
    let corrupt_rec = fx.records.join("corrupt.json");
    fs::write(&corrupt_rec, b"{corrupt").unwrap();
    let blocked_by_corrupt = fx.recover_with(&fx.recover_opts()).unwrap();
    assert!(!blocked_by_corrupt.errors.is_empty());
    assert!(orphan_dir.exists() && orphan_file.exists());
    assert!(same_prefix_user.join("backup.txt").exists());
    fs::remove_file(&corrupt_rec).unwrap();

    // 活跃锁存在时，跳过孤立临时残留清理
    let held = HeldWorkspaceLock::acquire("ws-ready-1");
    let busy_report = fx.recover_with(&fx.recover_opts()).unwrap();
    assert_eq!(busy_report.recovered, 0);
    assert!(
        busy_report
            .warnings
            .iter()
            .any(|w| w.contains("孤立临时残留"))
    );
    assert!(orphan_dir.exists() && orphan_file.exists());
    held.release();

    // dry-run 预览报告 2 项可清理残留，不修改磁盘
    let mut dry_opts = fx.recover_opts();
    dry_opts.dry_run = true;
    let dry = fx.recover_with(&dry_opts).unwrap();
    assert_eq!(dry.recovered, 2);
    assert!(dry.items.iter().all(|i| i.action == "plan"));
    assert!(orphan_dir.exists() && orphan_file.exists());

    // 正式 recover 安全清理 .yugfs-*，保留 Ready 工作空间、未知目录与外部哨兵
    let run = fx.recover_with(&fx.recover_opts()).unwrap();
    assert_eq!(run.recovered, 2);
    assert_eq!(run.failed, 0);
    assert!(!orphan_dir.exists());
    assert!(!orphan_file.exists());
    assert!(ready.path.exists());
    assert_eq!(
        fs::read_to_string(unknown_dir.join("notes.txt")).unwrap(),
        "do-not-touch"
    );
    assert_eq!(
        fs::read_to_string(same_prefix_user.join("backup.txt")).unwrap(),
        "keep-backup"
    );
    assert_eq!(
        fs::read_to_string(ext_sentinel.join("keep.txt")).unwrap(),
        "safe"
    );
}

#[test]
fn activity_locks_probe_cargo_lock_release_and_cancel() {
    let temp = tempfile::tempdir().unwrap();
    let src = local(temp.path()).unwrap();
    let target_dir = src.join("target");
    let custom_dir = src.join("custom-cache");
    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&custom_dir).unwrap();

    let cancel = CancelToken::default();

    // 未知标识直接拒绝
    let bad = check_activity_locks(&src, &[], &["unknown_lock".into()], &cancel).unwrap_err();
    assert_eq!(bad.code, "INVALID_ARGUMENT");

    // 仅 managed_writer 放行
    check_activity_locks(&src, &[], &["managed_writer".into()], &cancel).unwrap();

    // 无 .cargo-lock 文件时放行
    let acts = vec!["managed_writer".into(), "cargo_profile_lock".into()];
    check_activity_locks(&src, &["custom-cache".into()], &acts, &cancel).unwrap();

    // 存在残余未锁定的 .cargo-lock 文件时立刻放行
    fs::write(target_dir.join(".cargo-lock"), b"").unwrap();
    check_activity_locks(&src, &[], &acts, &cancel).unwrap();

    // 真实 Cargo profile 子目录（target/debug/.cargo-lock）持锁也必须拦截
    let debug_dir = target_dir.join("debug");
    fs::create_dir_all(&debug_dir).unwrap();
    fs::write(debug_dir.join(".cargo-lock"), b"").unwrap();
    {
        let dir_chain = Chain::open(&debug_dir).unwrap();
        let lock_handle = open_lock_file(dir_chain.last(), ".cargo-lock", true).unwrap();
        assert!(try_lock_file(&lock_handle, true).unwrap());
        let err = check_activity_locks(&src, &[], &acts, &cancel).unwrap_err();
        assert_eq!(err.code, "FILE_IN_USE");
    }
    check_activity_locks(&src, &[], &acts, &cancel).unwrap();

    // 1) 独立句柄持有 target/.cargo-lock 排他锁 -> 超时返回 FILE_IN_USE
    let target_pin = Chain::open(&target_dir).unwrap();
    let held_excl = open_lock_file(target_pin.last(), ".cargo-lock", true).unwrap();
    assert!(try_lock_file(&held_excl, true).unwrap());
    let err = check_activity_locks(&src, &[], &acts, &cancel).unwrap_err();
    assert_eq!(err.code, "FILE_IN_USE");
    assert_eq!(err.stage, "preflight");
    assert!(
        err.path
            .as_deref()
            .is_some_and(|p| p.ends_with(".cargo-lock"))
    );

    // 2) 持有锁期间触发取消信号，必须提前中止等待返回 CANCELLED
    let cancel_tok = CancelToken::default();
    let trigger = cancel_tok.clone();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(120));
        trigger.cancel();
    });
    let started = Instant::now();
    let cancelled = check_activity_locks(&src, &[], &acts, &cancel_tok).unwrap_err();
    t.join().unwrap();
    assert_eq!(cancelled.code, "CANCELLED");
    assert!(started.elapsed() < Duration::from_millis(800));

    // 3) 释放排他锁后立即放行
    drop(held_excl);
    check_activity_locks(&src, &[], &acts, &cancel).unwrap();

    // 4) 自定义缓存目录持有共享锁 -> 返回 FILE_IN_USE；等待期间释放则放行
    let custom_pin = Chain::open(&custom_dir).unwrap();
    let held_shared = open_lock_file(custom_pin.last(), ".cargo-lock", true).unwrap();
    assert!(try_lock_file(&held_shared, false).unwrap());
    let shared_err =
        check_activity_locks(&src, &["custom-cache".into()], &acts, &cancel).unwrap_err();
    assert_eq!(shared_err.code, "FILE_IN_USE");

    let releaser = thread::spawn(move || {
        thread::sleep(Duration::from_millis(180));
        drop(held_shared);
    });
    check_activity_locks(&src, &["custom-cache".into()], &acts, &cancel).unwrap();
    releaser.join().unwrap();
}

#[test]
fn safe_remove_clean_modified_untracked_and_unknown_ignored_protection() {
    let mut fx = Fixture::new();
    // 配置 .gitignore：含受管缓存 target/ 以及用户忽略文件 .env、.env.local、private-data/
    fx.commit_gitignore(
        "target/\n.env\n.env.local\nprivate-data/\n",
        "add gitignore",
    );

    let sibling = fx.add_worktree(
        &uid("sib"),
        "sib",
        Some("keep/sib"),
        Some(RecordState::Ready),
    );
    fs::write(sibling.path.join("sib.txt"), "sibling-intact").unwrap();

    // 1) 干净工作空间（分支上）正常非 force 删除
    let clean_id = uid("clean");
    let clean = fx.add_worktree(
        &clean_id,
        "clean",
        Some("feat/clean"),
        Some(RecordState::Ready),
    );
    let clean_info = fx.info(&clean_id).unwrap();
    assert_eq!(clean_info.usage_state, UsageState::Idle);
    assert_eq!(clean_info.head_preservation, HeadPreservation::OnBranch);
    assert_eq!(clean_info.dirty, Some(false));
    assert_eq!(clean_info.unknown_ignored_count, 0);

    let rm_clean = fx.remove_safe(&clean_id).unwrap();
    assert!(rm_clean.directory_removed);
    assert!(rm_clean.git_unregistered);
    assert!(rm_clean.record_removed);
    assert!(!clean.path.exists());
    assert!(
        !git::list_worktrees(&fx.repo)
            .unwrap()
            .iter()
            .any(|w| path_eq(&w.path, &clean.path))
    );

    // 2) 含已跟踪未提交修改默认拒绝删除
    let mod_id = uid("mod");
    let mod_ws = fx.add_worktree(&mod_id, "mod", Some("feat/mod"), Some(RecordState::Ready));
    fs::write(mod_ws.path.join("README.md"), "modified-by-user\n").unwrap();
    let mod_info = fx.info(&mod_id).unwrap();
    assert_eq!(mod_info.dirty, Some(true));
    assert_eq!(mod_info.tracked_modified_count, 1);
    let mod_err = fx.remove_safe(&mod_id).unwrap_err();
    assert_eq!(mod_err.code, "DIRTY_WORKSPACE");
    assert_eq!(
        fs::read_to_string(mod_ws.path.join("README.md")).unwrap(),
        "modified-by-user\n"
    );

    // 3) 含未跟踪文件（含类似前缀的用户目录 .yugfs-backup）默认拒绝删除
    let unt_id = uid("unt");
    let unt_ws = fx.add_worktree(&unt_id, "unt", Some("feat/unt"), Some(RecordState::Ready));
    fs::write(unt_ws.path.join("draft.txt"), "user-draft").unwrap();
    fs::create_dir_all(unt_ws.path.join(".yugfs-backup")).unwrap();
    fs::write(unt_ws.path.join(".yugfs-backup/notes.txt"), "keep").unwrap();
    let unt_info = fx.info(&unt_id).unwrap();
    assert_eq!(unt_info.dirty, Some(true));
    assert_eq!(unt_info.untracked_count, 2);
    let unt_err = fx.remove_safe(&unt_id).unwrap_err();
    assert_eq!(unt_err.code, "DIRTY_WORKSPACE");
    assert_eq!(
        fs::read_to_string(unt_ws.path.join("draft.txt")).unwrap(),
        "user-draft"
    );
    assert_eq!(
        fs::read_to_string(unt_ws.path.join(".yugfs-backup/notes.txt")).unwrap(),
        "keep"
    );

    // 4) 未知 ignored 文件（.env / private-data/）拒绝删除；已登记受管缓存 target/ 与引擎临时对象可安全清理
    let ign_id = uid("ign");
    let mut ign_ws = fx.add_worktree(&ign_id, "ign", Some("feat/ign"), Some(RecordState::Ready));
    let target_dir = ign_ws.path.join("target");
    fs::create_dir_all(target_dir.join("debug")).unwrap();
    fs::write(target_dir.join("debug/cache.bin"), b"build-cache").unwrap();
    let target_id = id(Chain::open(&target_dir).unwrap().last()).unwrap();
    ign_ws.managed_cache_paths = vec!["target".into()];
    ign_ws.managed_cache_ids.insert("target".into(), target_id);
    fx.save_record(&ign_ws, true);

    fs::write(ign_ws.path.join(".env"), "API_KEY=secret\n").unwrap();
    fs::create_dir_all(ign_ws.path.join("private-data")).unwrap();
    fs::write(ign_ws.path.join("private-data/local.json"), "{}").unwrap();

    let ign_info = fx.info(&ign_id).unwrap();
    assert_eq!(ign_info.dirty, Some(false));
    assert_eq!(ign_info.unknown_ignored_count, 2);
    assert!(ign_info.unknown_ignored_sample.iter().any(|s| s == ".env"));

    let ign_err = fx.remove_safe(&ign_id).unwrap_err();
    assert_eq!(ign_err.code, "UNKNOWN_IGNORED_FILES");
    assert!(ign_err.message.contains(".env"));
    assert!(ign_err.message.contains("--force"));
    // 拒绝后，未知忽略文件与受管缓存均完好保留
    assert_eq!(
        fs::read_to_string(ign_ws.path.join(".env")).unwrap(),
        "API_KEY=secret\n"
    );
    assert!(target_dir.join("debug/cache.bin").exists());

    // 4b) 已登记受管缓存内放入敏感文件 target/.env 时同样必须拒绝自动清理
    fs::remove_file(ign_ws.path.join(".env")).unwrap();
    fs::remove_dir_all(ign_ws.path.join("private-data")).unwrap();
    fs::write(target_dir.join(".env"), "SECRET_IN_TARGET=1").unwrap();
    let sens_err = fx.remove_safe(&ign_id).unwrap_err();
    assert_eq!(sens_err.code, "UNKNOWN_IGNORED_FILES");
    assert!(target_dir.join(".env").exists());
    fs::remove_file(target_dir.join(".env")).unwrap();

    // 4c) 移走敏感文件，保留已登记受管缓存 target/ 和引擎临时对象 .yugfs-* -> 非 force 删除安全清理并成功
    let engine_tmp = ign_ws.path.join(".yugfs-1a2b-18f43a2edfa0ccc4-1");
    fs::create_dir_all(&engine_tmp).unwrap();
    fs::write(engine_tmp.join("part.tmp"), b"tmp").unwrap();

    let ok_rm = fx.remove_safe(&ign_id).unwrap();
    assert!(ok_rm.directory_removed);
    assert!(ok_rm.git_unregistered);
    assert!(!ign_ws.path.exists());

    // 4d) 未登记为受管缓存的 target/（标准模式创建后手工产生）一律按未知忽略文件保护
    let unreg_cache_id = uid("unreg-cache");
    let unreg_cache = fx.add_worktree(
        &unreg_cache_id,
        "unregc",
        Some("feat/unregc"),
        Some(RecordState::Ready),
    );
    fs::create_dir_all(unreg_cache.path.join("target")).unwrap();
    fs::write(unreg_cache.path.join("target/manual.dat"), b"user-data").unwrap();
    let unreg_cache_err = fx.remove_safe(&unreg_cache_id).unwrap_err();
    assert_eq!(unreg_cache_err.code, "UNKNOWN_IGNORED_FILES");
    assert!(unreg_cache.path.join("target/manual.dat").exists());

    // 验证主仓与其他工作空间完好
    assert_eq!(
        fs::read_to_string(fx.repo.join("README.md")).unwrap(),
        "hello\n"
    );
    assert_eq!(
        fs::read_to_string(sibling.path.join("sib.txt")).unwrap(),
        "sibling-intact"
    );
}

#[test]
fn detached_head_unsaved_blocked_and_saved_by_branch_tag_or_remote_allowed() {
    let fx = Fixture::new();

    // 1) 未被任何持久引用保存的 detached HEAD 提交 -> 默认拒绝，错误信息给建分支建议，--force 允许放弃
    let unsaved_id = uid("det-unsaved");
    let unsaved = fx.add_worktree(&unsaved_id, "det-unsaved", None, Some(RecordState::Ready));
    fs::write(unsaved.path.join("work.txt"), "new-commit\n").unwrap();
    test_git(&unsaved.path, &["add", "work.txt"]);
    test_git(&unsaved.path, &["commit", "-qm", "unsaved detached commit"]);
    let unsaved_oid = test_git(&unsaved.path, &["rev-parse", "HEAD"]);

    let info = fx.info(&unsaved_id).unwrap();
    assert!(info.detached_head);
    assert_eq!(info.detached_commit_saved, Some(false));
    assert_eq!(info.head_preservation, HeadPreservation::UnsavedDetached);
    assert_eq!(info.actual_head.as_deref(), Some(unsaved_oid.as_str()));

    let err = fx.remove_safe(&unsaved_id).unwrap_err();
    assert_eq!(err.code, "UNSAVED_COMMITS");
    assert!(err.message.contains("switch -c"));
    assert!(err.message.contains("git branch"));
    assert!(unsaved.path.exists());

    // 显式 --force 放弃后成功移除
    let forced = fx.remove_force(&unsaved_id).unwrap();
    assert!(forced.directory_removed);
    assert!(forced.git_unregistered);
    assert!(!unsaved.path.exists());

    // 2) 已被分支保存的 detached HEAD（默认停在 main 所在提交）允许正常非 force 删除
    let by_branch_id = uid("det-branch");
    let by_branch = fx.add_worktree(&by_branch_id, "det-branch", None, Some(RecordState::Ready));
    let bb_info = fx.info(&by_branch_id).unwrap();
    assert!(bb_info.detached_head);
    assert_eq!(bb_info.detached_commit_saved, Some(true));
    assert_eq!(bb_info.head_preservation, HeadPreservation::SavedByRef);
    let bb_rm = fx.remove_safe(&by_branch_id).unwrap();
    assert!(bb_rm.directory_removed && bb_rm.git_unregistered);
    assert!(!by_branch.path.exists());

    // 3) 已被附注标签保存的 detached HEAD 提交允许正常非 force 删除
    let by_tag_id = uid("det-tag");
    let by_tag = fx.add_worktree(&by_tag_id, "det-tag", None, Some(RecordState::Ready));
    fs::write(by_tag.path.join("tagged.txt"), "saved-by-tag\n").unwrap();
    test_git(&by_tag.path, &["add", "tagged.txt"]);
    test_git(&by_tag.path, &["commit", "-qm", "commit for tag"]);
    test_git(
        &by_tag.path,
        &["tag", "-a", "v1.0-saved", "-m", "annotated tag"],
    );
    let tag_info = fx.info(&by_tag_id).unwrap();
    assert!(tag_info.detached_head);
    assert_eq!(tag_info.detached_commit_saved, Some(true));
    assert_eq!(tag_info.head_preservation, HeadPreservation::SavedByRef);
    let tag_rm = fx.remove_safe(&by_tag_id).unwrap();
    assert!(tag_rm.directory_removed && tag_rm.git_unregistered);

    // 4) 已被远程引用 refs/remotes/origin/saved 保存的 detached HEAD 提交允许正常非 force 删除
    let by_rem_id = uid("det-rem");
    let by_rem = fx.add_worktree(&by_rem_id, "det-rem", None, Some(RecordState::Ready));
    fs::write(by_rem.path.join("remote.txt"), "saved-by-remote\n").unwrap();
    test_git(&by_rem.path, &["add", "remote.txt"]);
    test_git(&by_rem.path, &["commit", "-qm", "commit for remote ref"]);
    let rem_oid = test_git(&by_rem.path, &["rev-parse", "HEAD"]);
    test_git(
        &fx.repo,
        &["update-ref", "refs/remotes/origin/saved", &rem_oid],
    );
    let rem_info = fx.info(&by_rem_id).unwrap();
    assert_eq!(rem_info.head_preservation, HeadPreservation::SavedByRef);
    let rem_rm = fx.remove_safe(&by_rem_id).unwrap();
    assert!(rem_rm.directory_removed && rem_rm.git_unregistered);
}

#[test]
fn broken_or_missing_git_registration_conservatively_protected() {
    let fx = Fixture::new();

    // 1) .git 文件损坏（删除 .git）-> 默认拒绝删除并保留用户文件
    let broken_id = uid("broken-git");
    let broken = fx.add_worktree(
        &broken_id,
        "broken",
        Some("feat/broken"),
        Some(RecordState::Ready),
    );
    fs::write(broken.path.join("precious.txt"), "do-not-lose").unwrap();
    fs::remove_file(broken.path.join(".git")).unwrap();

    let err = fx.remove_safe(&broken_id).unwrap_err();
    assert_eq!(err.code, "WORKSPACE_UNREGISTERED");
    assert_eq!(
        fs::read_to_string(broken.path.join("precious.txt")).unwrap(),
        "do-not-lose"
    );

    // 2) Git 登记丢失（目录存在但未在 Git worktrees 中）-> 默认拒绝 remove 和 recover
    let unreg_id = uid("unreg-dir");
    let unreg_dir = fx.project_dir().join(format!("unreg-{unreg_id}"));
    fx.register_raw_dir(
        &unreg_id,
        "unreg",
        &unreg_dir,
        &fx.project_key,
        Some(RecordState::Failed),
    );
    fs::write(unreg_dir.join("user.txt"), "keep-me").unwrap();

    let mut rec_opts = fx.recover_opts();
    rec_opts.target = Some(unreg_id.clone());
    let rec_err = fx.recover_with(&rec_opts).unwrap_err();
    assert_eq!(rec_err.code, "WORKSPACE_UNREGISTERED");
    assert_eq!(
        fs::read_to_string(unreg_dir.join("user.txt")).unwrap(),
        "keep-me"
    );

    // 移除用户文件后，真正空的预检出失败目录可被 recover 安全清理
    fs::remove_file(unreg_dir.join("user.txt")).unwrap();
    let rec_ok = fx.recover_with(&rec_opts).unwrap();
    assert_eq!(rec_ok.recovered, 1);
    assert!(!unreg_dir.exists());
}

#[test]
fn active_build_lock_and_workspace_lease_block_remove_and_report_usage_state() {
    let mut fx = Fixture::new();
    fx.commit_gitignore("target/\n", "ignore target");

    let ws_id = uid("usage");
    let mut ws = fx.add_worktree(
        &ws_id,
        "usage",
        Some("feat/usage"),
        Some(RecordState::Ready),
    );
    let target_dir = ws.path.join("target/debug");
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join(".cargo-lock"), b"").unwrap();
    ws.managed_cache_paths = vec!["target".into()];
    fx.save_record(&ws, true);

    // 1) 活跃构建锁（.cargo-lock）-> usage_state == Building，默认拒绝删除
    {
        let target_chain = Chain::open(&target_dir).unwrap();
        let cargo_lock = open_lock_file(target_chain.last(), ".cargo-lock", true).unwrap();
        assert!(try_lock_file(&cargo_lock, true).unwrap());

        let building_info = fx.info(&ws_id).unwrap();
        assert_eq!(building_info.usage_state, UsageState::Building);
        assert_eq!(building_info.active_build_detected, Some(true));

        let build_err = fx.remove_safe(&ws_id).unwrap_err();
        assert_eq!(build_err.code, "FILE_IN_USE");
    }

    // 2) 活跃 WorkspaceLease（LockFileEx）-> usage_state == Leased，默认拒绝删除
    let lease = acquire_lease_by_id(&ws_id, "yug-loop", "agent-session").unwrap();
    assert_eq!(lease.info().holder, "yug-loop");
    assert_eq!(lease.info().purpose, "agent-session");
    assert_eq!(lease.info().pid, std::process::id());
    assert!(lease.info().active);

    let leased_info = fx.info(&ws_id).unwrap();
    assert_eq!(leased_info.usage_state, UsageState::Leased);
    assert_eq!(leased_info.active_leases.len(), 1);
    assert_eq!(leased_info.active_leases[0].lease_id, lease.info().lease_id);

    let lease_err = fx.remove_safe(&ws_id).unwrap_err();
    assert_eq!(lease_err.code, "WORKSPACE_IN_USE");
    assert!(lease_err.message.contains("yug-loop"));

    // 外部调用 release_lease_by_id 不能强拆活跃的 LockFileEx 租约
    let rel_denied = release_lease_by_id(&ws_id, &lease.info().lease_id).unwrap_err();
    assert_eq!(rel_denied.code, "WORKSPACE_IN_USE");

    // 释放租约后恢复 Idle，且可安全非 force 删除
    lease.release().unwrap();
    assert!(inspect_leases(&ws_id).unwrap().is_empty());
    let idle_info = fx.info(&ws_id).unwrap();
    assert_eq!(idle_info.usage_state, UsageState::Idle);
    assert!(idle_info.active_leases.is_empty());

    // 3) 模拟持锁进程崩溃遗留的失效 lock-backed 租约 JSON -> 探测为 inactive，不阻塞删除
    let (lease_dir, dir_chain) = ensure_lease_dir(&ws_id).unwrap();
    let stale_rec = LeaseRecord {
        lease_id: "lease-crashed-1".into(),
        workspace_id: ws_id.clone(),
        holder: "crashed-agent".into(),
        purpose: "aborted".into(),
        pid: 999_999,
        acquired_at_ms: now_ms(),
        lock_backed: true,
    };
    let mut f = child(dir_chain.last(), "lease-crashed-1.json", Some(false), false).unwrap();
    write(&mut f, &stale_rec).unwrap();
    drop(f);
    let inspected = inspect_leases(&ws_id).unwrap();
    assert_eq!(inspected.len(), 1);
    assert!(!inspected[0].active);
    let _ = lease_dir;

    let ok = fx.remove_safe(&ws_id).unwrap();
    assert!(ok.directory_removed && ok.git_unregistered && ok.record_removed);
    assert!(!ws.path.exists());
}

#[test]
fn toctou_modification_after_preflight_intercepted_by_safe_remove() {
    let mut fx = Fixture::new();
    fx.commit_gitignore(".env\n", "ignore env");

    // 1) 预检通过后、紧挨 git worktree remove 前修改已跟踪文件 -> 非 force git worktree remove 拦截，绝不降级删除
    let t1_id = uid("toctou-mod");
    let t1 = fx.add_worktree(&t1_id, "t1", Some("feat/t1"), Some(RecordState::Ready));
    let mod_hook = |ws_path: &Path| {
        fs::write(ws_path.join("README.md"), "late-edit\n").unwrap();
    };
    let err1 = fx
        .remove_with_hooks(
            &fx.remove_opts(&t1_id),
            &RemoveTestHooks {
                after_removing_persisted: None,
                before_git_worktree_remove: Some(&mod_hook),
            },
        )
        .unwrap_err();
    assert_eq!(err1.code, "GIT_ERROR");
    assert!(t1.path.exists());
    assert_eq!(
        fs::read_to_string(t1.path.join("README.md")).unwrap(),
        "late-edit\n"
    );

    // 2) 预检通过后、紧挨 git worktree remove 前新增未跟踪文件 -> Git 非 force 拦截，保留文件
    let t2_id = uid("toctou-unt");
    let t2 = fx.add_worktree(&t2_id, "t2", Some("feat/t2"), Some(RecordState::Ready));
    let unt_hook = |ws_path: &Path| {
        fs::write(ws_path.join("late-new.txt"), "precious-new").unwrap();
    };
    let err2 = fx
        .remove_with_hooks(
            &fx.remove_opts(&t2_id),
            &RemoveTestHooks {
                after_removing_persisted: None,
                before_git_worktree_remove: Some(&unt_hook),
            },
        )
        .unwrap_err();
    assert_eq!(err2.code, "GIT_ERROR");
    assert_eq!(
        fs::read_to_string(t2.path.join("late-new.txt")).unwrap(),
        "precious-new"
    );

    // 3) 预检通过后写入未知 ignored 文件 .env -> 二次状态复查拦截，保留 .env 与目录
    let t3_id = uid("toctou-ign");
    let t3 = fx.add_worktree(&t3_id, "t3", Some("feat/t3"), Some(RecordState::Ready));
    let env_hook = |ws_path: &Path| {
        fs::write(ws_path.join(".env"), "SECRET=late").unwrap();
    };
    let err3 = fx
        .remove_with_hooks(
            &fx.remove_opts(&t3_id),
            &RemoveTestHooks {
                after_removing_persisted: Some(&env_hook),
                before_git_worktree_remove: None,
            },
        )
        .unwrap_err();
    assert_eq!(err3.code, "UNKNOWN_IGNORED_FILES");
    assert_eq!(
        fs::read_to_string(t3.path.join(".env")).unwrap(),
        "SECRET=late"
    );
}

#[test]
fn cancel_during_remove_preserves_removing_state_for_recover() {
    let fx = Fixture::new();
    let ws_id = uid("cancel-rm");
    let ws = fx.add_worktree(
        &ws_id,
        "cancel-rm",
        Some("feat/cancel-rm"),
        Some(RecordState::Ready),
    );

    let cancel = CancelToken::default();
    let trigger = cancel.clone();
    let cancel_hook = move |_: &Path| {
        trigger.cancel();
    };

    let mut opts = fx.remove_opts(&ws_id);
    opts.cancel = cancel;
    let err = fx
        .remove_with_hooks(
            &opts,
            &RemoveTestHooks {
                after_removing_persisted: Some(&cancel_hook),
                before_git_worktree_remove: None,
            },
        )
        .unwrap_err();
    assert_eq!(err.code, "CANCELLED");
    assert_eq!(err.exit_code(), 130);
    assert!(ws.path.exists());

    // 记录保持 Removing 状态可供 recover 检查与安全收尾
    let info = fx.info(&ws_id).unwrap();
    assert_eq!(info.record_state, Some(RecordState::Removing));
    assert_eq!(info.status, WorkspaceStatus::Incomplete);
    assert_eq!(info.usage_state, UsageState::Removing);
    assert!(info.recoverable);
    assert_eq!(
        info.last_error.as_ref().map(|e| e.code.as_str()),
        Some("CANCELLED")
    );

    let mut rec_opts = fx.recover_opts();
    rec_opts.target = Some(ws_id.clone());
    let recovered = fx.recover_with(&rec_opts).unwrap();
    assert_eq!(recovered.recovered, 1);
    assert!(!ws.path.exists());
    assert!(!fx.records.join(format!("{ws_id}.json")).exists());
}

#[test]
fn force_cannot_bypass_reparse_point_or_root_overlap_boundaries() {
    let fx = Fixture::new();
    let external = fx._temp.path().join("ext-target");
    fs::create_dir_all(&external).unwrap();
    fs::write(external.join("secret.txt"), "must-survive").unwrap();

    // 把工作空间根目录替换成指向外部目录的 Junction -> 即使 --force 也必须硬拒绝
    let ws_id = uid("junc-root");
    let ws = fx.add_worktree(&ws_id, "junc-root", None, Some(RecordState::Ready));
    test_git(
        &fx.repo,
        &["worktree", "remove", "--force", ws.path.to_str().unwrap()],
    );
    create_junction(&ws.path, &external);

    let err = fx.remove_force(&ws_id).unwrap_err();
    assert_eq!(err.code, "PATH_UNSAFE");
    assert_eq!(
        fs::read_to_string(external.join("secret.txt")).unwrap(),
        "must-survive"
    );
}

#[test]
fn git_global_prune_restricted_preserves_external_worktrees_and_explicit_preview() {
    let fx = Fixture::new();

    // 外部工具创建的 3 个 Worktree：正常外部、暂时不可访问（目录移除、未锁定）、已锁定且目录移除
    let ext_alive = fx._temp.path().join("ext-alive");
    let ext_offline = fx._temp.path().join("ext-offline");
    let ext_locked_offline = fx._temp.path().join("ext-locked-offline");
    for (p, b) in [
        (&ext_alive, "ext/alive"),
        (&ext_offline, "ext/offline"),
        (&ext_locked_offline, "ext/locked-offline"),
    ] {
        test_git(
            &fx.repo,
            &[
                "worktree",
                "add",
                "-b",
                b,
                "--",
                p.to_str().unwrap(),
                &fx.head,
            ],
        );
    }
    fs::write(ext_alive.join("ext.txt"), "ext-alive-data").unwrap();
    test_git(
        &fx.repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "offline-disk",
            ext_locked_offline.to_str().unwrap(),
        ],
    );
    fs::remove_dir_all(&ext_offline).unwrap();
    fs::remove_dir_all(&ext_locked_offline).unwrap();

    // YuGFS 工作空间：1) 目录外部缺失（recover）；2) .git 损坏（force remove）；3) 正常干净（safe remove）
    let missing_id = uid("p1-miss");
    let missing = fx.add_worktree(&missing_id, "p1-miss", None, Some(RecordState::Ready));
    fs::remove_dir_all(&missing.path).unwrap();

    let broken_id = uid("p1-broken");
    let broken = fx.add_worktree(&broken_id, "p1-broken", None, Some(RecordState::Ready));
    fs::remove_file(broken.path.join(".git")).unwrap();

    let clean_id = uid("p1-clean");
    let clean = fx.add_worktree(
        &clean_id,
        "p1-clean",
        Some("yug/clean"),
        Some(RecordState::Ready),
    );

    // 1) 安全删除干净工作空间 -> 精确注销成功
    let rm_clean = fx.remove_safe(&clean_id).unwrap();
    assert!(rm_clean.directory_removed);
    assert!(rm_clean.git_unregistered);
    assert!(!clean.path.exists());

    // 2) 强制删除 .git 损坏的工作空间 -> 严禁自动全局 prune，git_unregistered == false
    let rm_broken = fx.remove_force(&broken_id).unwrap();
    assert!(rm_broken.directory_removed);
    assert!(!rm_broken.git_unregistered);
    assert!(rm_broken.warnings.iter().any(|w| w.contains("prune-git")));

    // 3) recover 清理缺失工作空间记录 -> 严禁自动全局 prune，git_unregistered == false
    let mut rec_opts = fx.recover_opts();
    rec_opts.target = Some(missing_id.clone());
    let rec_missing = fx.recover_with(&rec_opts).unwrap();
    assert_eq!(rec_missing.recovered, 1);
    assert!(!rec_missing.items[0].git_unregistered);

    // 核心断言：外部工具创建的 3 个 Worktree（包括未锁定的离线 ext_offline！）全部完好保留在 Git 中
    let after_ops = git::list_worktrees(&fx.repo).unwrap();
    assert!(after_ops.iter().any(|w| path_eq(&w.path, &ext_alive)));
    assert!(after_ops.iter().any(|w| path_eq(&w.path, &ext_offline)));
    assert!(
        after_ops
            .iter()
            .any(|w| path_eq(&w.path, &ext_locked_offline))
    );
    assert!(!after_ops.iter().any(|w| path_eq(&w.path, &clean.path)));

    // 4) 未授权（dry_run=false, yes=false）必须拒绝执行全局 prune
    let refused = git_worktree_prune(&PruneGitOptions {
        repo: fx.repo.clone(),
        dry_run: false,
        yes: false,
    })
    .unwrap_err();
    assert_eq!(refused.code, "INVALID_ARGUMENT");

    // 5) 独立预览准确列出受影响工作树，不修改 Git 状态
    let preview = git_worktree_prune_preview(&fx.repo).unwrap();
    assert!(preview.dry_run);
    assert!(!preview.pruned);
    assert!(
        preview
            .candidates
            .iter()
            .any(|c| path_eq(&c.path, &ext_offline) && !c.managed_by_yugfs)
    );
    assert!(
        preview
            .candidates
            .iter()
            .any(|c| path_eq(&c.path, &missing.path))
    );
    assert!(!preview.git_output.is_empty());
    assert!(preview.warnings.iter().any(|w| w.contains("外部工作树")));
    assert!(
        git::list_worktrees(&fx.repo)
            .unwrap()
            .iter()
            .any(|w| path_eq(&w.path, &ext_offline))
    );

    // 6) 显式授权执行后清理可修剪条目，但外部存活与已锁定 Worktree 仍完好无损
    let pruned = git_worktree_prune(&PruneGitOptions {
        repo: fx.repo.clone(),
        dry_run: false,
        yes: true,
    })
    .unwrap();
    assert!(pruned.pruned);
    let final_wts = git::list_worktrees(&fx.repo).unwrap();
    assert!(final_wts.iter().any(|w| path_eq(&w.path, &ext_alive)));
    assert!(
        final_wts
            .iter()
            .any(|w| path_eq(&w.path, &ext_locked_offline))
    );
    assert!(!final_wts.iter().any(|w| path_eq(&w.path, &ext_offline)));
    assert_eq!(
        fs::read_to_string(ext_alive.join("ext.txt")).unwrap(),
        "ext-alive-data"
    );
    assert_eq!(
        fs::read_to_string(fx.repo.join("README.md")).unwrap(),
        "hello\n"
    );
}

#[test]
fn project_list_and_targeted_recovery_use_only_matching_records() {
    let fx = Fixture::new();
    let other = Fixture::new();
    let target = fx.add_worktree("ws-target", "shared", None, Some(RecordState::Ready));
    let unrelated = other.add_worktree("ws-other", "shared", None, Some(RecordState::Ready));
    fx.save_record(&unrelated, false);

    let list = fx.list().unwrap();
    assert_eq!(list.workspaces.len(), 1);
    assert_eq!(list.workspaces[0].workspace_id, target.workspace_id);

    let mut opts = fx.recover_opts();
    opts.dry_run = true;
    opts.target = Some("shared".into());
    // 跨项目同名不会引发歧义，当前项目的正常工作区仍然拒绝恢复。
    assert_eq!(fx.recover_with(&opts).unwrap_err().code, "INVALID_ARGUMENT");
    opts.target = Some(unrelated.workspace_id);
    assert_eq!(
        fx.recover_with(&opts).unwrap_err().code,
        "WORKSPACE_NOT_FOUND"
    );
}
