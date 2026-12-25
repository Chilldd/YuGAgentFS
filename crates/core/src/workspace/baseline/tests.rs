use super::{
    BASELINE_IMMUTABILITY_MODE, Baseline, BaselineCreateOptions, BaselineInfo,
    BaselineIntegrityReport, BaselineList, BaselinePruneOptions, BaselinePruneReport,
    BaselineRecoverOptions, BaselineRecoverReport, BaselineRemoveOptions, BaselineRemoveResult,
    BaselineStatus,
    create::create_baseline_with_layout,
    inspect::{baseline_info_in_root, baseline_info_in_root_verified, list_baselines_in_root},
    integrity::verify_baseline_integrity_in_root,
    lock::BaselineLock,
    record::{baseline_record_file, read_baseline_record, save_baseline_record},
    recovery::recover_baselines_in_root,
    remove::{prune_baselines_in_root, remove_baseline_in_root},
};
use crate::{
    CancelToken, Engine, Result, operation_id,
    storage::platform::{Chain, basic, capabilities, id, local, open_lock_file, try_lock_file},
    workspace::{
        Initialization, Mode, Options, Workspace,
        git::{Repo, RepoRef},
        lifecycle::RecordState,
        profiles,
    },
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    thread,
    time::Duration,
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

fn clear_readonly(path: &Path) {
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, SetFileAttributesW};
    use windows::core::HSTRING;
    unsafe {
        SetFileAttributesW(&HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_NORMAL).unwrap();
    }
}

fn overwrite_same_size_preserve_timestamps_and_readonly(path: &Path, replacement: &[u8]) {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO, FileBasicInfo, SetFileInformationByHandle,
    };

    let orig_meta = fs::metadata(path).unwrap();
    assert_eq!(
        orig_meta.len() as usize,
        replacement.len(),
        "测试篡改载荷必须与原文件字节长度完全一致"
    );
    let orig_handle = OpenOptions::new().read(true).open(path).unwrap();
    let orig_basic = basic(&orig_handle).unwrap();
    drop(orig_handle);

    // 1. 外部程序清除只读属性
    clear_readonly(path);

    // 2. 用完全相同的字节长度覆盖内容并精确回写原 mtime/atime/ctime 与只读属性
    {
        let mut f = OpenOptions::new().write(true).open(path).unwrap();
        f.write_all(replacement).unwrap();
        f.sync_all().unwrap();
        let restore = FILE_BASIC_INFO {
            CreationTime: orig_basic.CreationTime,
            LastAccessTime: orig_basic.LastAccessTime,
            LastWriteTime: orig_basic.LastWriteTime,
            ChangeTime: 0,
            FileAttributes: orig_basic.FileAttributes | FILE_ATTRIBUTE_READONLY.0,
        };
        unsafe {
            SetFileInformationByHandle(
                HANDLE(f.as_raw_handle()),
                FileBasicInfo,
                (&restore as *const FILE_BASIC_INFO).cast(),
                std::mem::size_of_val(&restore) as u32,
            )
            .unwrap();
        }
    }

    // 核对文件大小、mtime、atime 与只读属性均与原文件一致
    let after_handle = OpenOptions::new().read(true).open(path).unwrap();
    let after_basic = basic(&after_handle).unwrap();
    assert_eq!(after_handle.metadata().unwrap().len(), orig_meta.len());
    assert_eq!(after_basic.LastWriteTime, orig_basic.LastWriteTime);
    assert_eq!(after_basic.LastAccessTime, orig_basic.LastAccessTime);
    assert!(after_basic.FileAttributes & FILE_ATTRIBUTE_READONLY.0 != 0);
}

struct Fixture {
    _temp: tempfile::TempDir,
    repo: PathBuf,
    root: PathBuf,
    volume: String,
    project_key: String,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = local(temp.path()).unwrap();
        let repo = base.join("repo");
        let root = base.join("mgmt");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&root).unwrap();
        test_git(&repo, &["init", "-q", "-b", "main"]);
        test_git(&repo, &["config", "--local", "core.autocrlf", "false"]);
        for (file, data) in [
            ("Cargo.toml", "[package]\nname='fixture'\nversion='1.0.0'"),
            ("Cargo.lock", "# lock"),
            ("package.json", r#"{"dependencies":{"vite":"6"}}"#),
            ("package-lock.json", "{}"),
            (".gitignore", "/target/\n/node_modules/\n"),
            ("src.txt", "v1\n"),
        ] {
            fs::write(repo.join(file), data).unwrap();
        }
        test_git(&repo, &["add", "."]);
        test_git(&repo, &["commit", "-qm", "init"]);
        fs::create_dir_all(repo.join("target")).unwrap();
        fs::write(repo.join("target/cache.bin"), b"cached-cargo-v1").unwrap();
        fs::write(repo.join("target/.cargo-lock"), b"").unwrap();
        fs::create_dir_all(repo.join("node_modules/.vite")).unwrap();
        fs::write(repo.join("node_modules/pkg.js"), b"module.exports=1").unwrap();
        fs::write(repo.join("node_modules/.vite/tmp"), b"ignored").unwrap();

        let info = RepoRef::load(&repo).unwrap();
        let volume = capabilities(Chain::open(&repo).unwrap().last())
            .unwrap()
            .volume;
        Self {
            _temp: temp,
            repo,
            root,
            volume,
            project_key: info.key,
        }
    }

    fn init_info(&self) -> Initialization {
        Initialization {
            volume: self.volume.clone(),
            root: self.root.clone(),
            needs_init: false,
            initialized: true,
        }
    }

    fn load_repo(&self) -> Repo {
        Repo::load(&Options {
            repo: self.repo.clone(),
            ..Options::default()
        })
        .unwrap()
    }

    fn make_workspace(&self, repo: &Repo, name: &str, path: PathBuf, mode: Mode) -> Workspace {
        Workspace {
            workspace_id: operation_id(),
            name: name.into(),
            path,
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: None,
            management: self.init_info(),
            requested_mode: mode,
            actual_mode: Mode::Standard,
            clone_supported: false,
            clone_verified: None,
            cloned_bytes: 0,
            copied_bytes: 0,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        }
    }

    fn capture(&self, name: &str, tasks: Vec<&str>, dry_run: bool) -> Result<Baseline> {
        let repo = Repo::load(&Options {
            repo: self.repo.clone(),
            ..Options::default()
        })?;
        let opts = BaselineCreateOptions {
            repo: self.repo.clone(),
            name: Some(name.into()),
            mode: Mode::CachedCopy,
            tasks: tasks.into_iter().map(str::to_owned).collect(),
            source: None, // 故意省略 source，验证默认回落至 --repo 而非当前进程工作目录
            source_stable: true,
            dry_run,
            ..BaselineCreateOptions::default()
        };
        create_baseline_with_layout(&Engine::new(), &repo, self.init_info(), &opts, false)
    }

    fn list(&self) -> Result<BaselineList> {
        list_baselines_in_root(&self.root, &self.volume, Some(&self.project_key), None)
    }

    fn info(&self, target: &str) -> Result<BaselineInfo> {
        baseline_info_in_root(&self.root, &self.volume, Some(&self.project_key), target)
    }

    fn info_verified(&self, target: &str) -> Result<BaselineInfo> {
        baseline_info_in_root_verified(
            &self.root,
            &self.volume,
            Some(&self.project_key),
            target,
            true,
        )
    }

    fn verify(&self, target: &str) -> Result<BaselineIntegrityReport> {
        verify_baseline_integrity_in_root(
            &self.root,
            &self.volume,
            Some(&self.project_key),
            target,
            &CancelToken::default(),
        )
    }

    fn remove(&self, target: &str, dry_run: bool) -> Result<BaselineRemoveResult> {
        remove_baseline_in_root(
            &self.root,
            &self.volume,
            Some(&self.project_key),
            &BaselineRemoveOptions {
                repo: self.repo.clone(),
                target: target.into(),
                all: false,
                dry_run,
                cancel: CancelToken::default(),
            },
        )
    }

    fn prune(&self, keep: Option<usize>, dry_run: bool) -> Result<BaselinePruneReport> {
        prune_baselines_in_root(
            &self.root,
            &self.volume,
            Some(&self.project_key),
            None,
            &BaselinePruneOptions {
                repo: self.repo.clone(),
                all: false,
                keep,
                dry_run,
                cancel: CancelToken::default(),
            },
        )
    }

    fn recover(&self, target: Option<&str>, dry_run: bool) -> Result<BaselineRecoverReport> {
        recover_baselines_in_root(
            &self.root,
            &self.volume,
            Some(&self.project_key),
            None,
            &BaselineRecoverOptions {
                repo: self.repo.clone(),
                target: target.map(str::to_owned),
                all: false,
                dry_run,
                cancel: CancelToken::default(),
            },
        )
    }
}

#[test]
fn baseline_capture_and_workspace_inherit_end_to_end() {
    let fx = Fixture::new();
    let engine = Engine::new();

    // 缺少 --source-stable 必须拒绝
    let repo = fx.load_repo();
    let no_stable = create_baseline_with_layout(
        &engine,
        &repo,
        fx.init_info(),
        &BaselineCreateOptions {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into()],
            source: Some(fx.repo.clone()),
            source_stable: false,
            ..BaselineCreateOptions::default()
        },
        false,
    )
    .unwrap_err();
    assert_eq!(no_stable.code, "INVALID_ARGUMENT");

    // dry-run 不创建目录与记录
    let preview = fx.capture("base", vec![".:cargo", ".:npm"], true).unwrap();
    assert!(!preview.directory_created);
    assert!(!preview.ready);
    assert!(!preview.path.exists());
    assert_eq!(preview.transfers.len(), 2);

    // 真实捕获 Baseline（含 .cargo-lock 和 .vite 过滤）
    let bl = fx.capture("base", vec![".:cargo", ".:npm"], false).unwrap();
    assert!(bl.ready);
    assert_eq!(bl.actual_mode, Mode::CachedCopy);
    assert_eq!(bl.entries.len(), 2);
    assert!(bl.path.join("target/cache.bin").exists());
    assert!(!bl.path.join("target/.cargo-lock").exists());
    assert!(bl.path.join("node_modules/pkg.js").exists());
    assert!(!bl.path.join("node_modules/.vite").exists());

    // list 与 info 核对
    let listed = fx.list().unwrap();
    assert_eq!(listed.baselines.len(), 1);
    assert_eq!(listed.baselines[0].status, BaselineStatus::Ready);
    assert!(listed.baselines[0].entries_intact);
    let by_name = fx.info("base").unwrap();
    assert_eq!(by_name.baseline_id, bl.baseline_id);

    // 修改源主仓的缓存与跟踪文件，验证受管 Baseline 与源彻底解耦
    fs::write(fx.repo.join("target/cache.bin"), b"mutated-in-source").unwrap();
    fs::write(fx.repo.join("src.txt"), "dirty-source\n").unwrap();

    // 1) 自动匹配 Baseline（不传 --source、不传 --baseline、不传 --source-stable）
    let wt1 = fx.root.join("wt-auto");
    test_git(
        &fx.repo,
        &[
            "worktree",
            "add",
            "--detach",
            "--",
            wt1.to_str().unwrap(),
            &repo.oid,
        ],
    );
    let auto_opts = Options {
        repo: fx.repo.clone(),
        mode: Mode::CachedCopy,
        tasks: vec![".:cargo".into()],
        ..Options::default()
    };
    let mut ws = fx.make_workspace(&repo, "wt-auto", wt1.clone(), auto_opts.mode);
    ws.directory_created = true;
    ws.workspace_created = true;
    ws.source_ready = true;
    let src = profiles::plan(&engine, &repo, &auto_opts, &mut ws).unwrap();
    assert_eq!(ws.baseline_id.as_deref(), Some(bl.baseline_id.as_str()));
    assert_eq!(ws.actual_mode, Mode::CachedCopy);
    profiles::execute(&engine, &repo, &auto_opts, &mut ws, src.as_ref()).unwrap();
    assert_eq!(
        fs::read(wt1.join("target/cache.bin")).unwrap(),
        b"cached-cargo-v1"
    );

    // 2) 显式 --baseline 且省略 --task，自动继承 Baseline 的全部任务
    let explicit_opts = Options {
        repo: fx.repo.clone(),
        mode: Mode::CachedCopy,
        baseline: Some("base".into()),
        ..Options::default()
    };
    let mut ws2 = fx.make_workspace(
        &repo,
        "wt-explicit",
        fx.root.join("wt-explicit"),
        explicit_opts.mode,
    );
    let _ = profiles::plan(&engine, &repo, &explicit_opts, &mut ws2).unwrap();
    assert_eq!(ws2.baseline_id.as_deref(), Some(bl.baseline_id.as_str()));
    assert_eq!(ws2.transfers.len(), 2);

    // 3) 参数互斥与 Standard 模式校验
    let conflict_opts = Options {
        repo: fx.repo.clone(),
        mode: Mode::CachedCopy,
        source: Some(fx.repo.clone()),
        baseline: Some("base".into()),
        ..Options::default()
    };
    assert_eq!(
        profiles::plan(&engine, &repo, &conflict_opts, &mut ws2)
            .err()
            .unwrap()
            .code,
        "INVALID_ARGUMENT"
    );
    let std_opts = Options {
        repo: fx.repo.clone(),
        mode: Mode::Standard,
        baseline: Some("base".into()),
        ..Options::default()
    };
    assert_eq!(
        profiles::plan(&engine, &repo, &std_opts, &mut ws2)
            .err()
            .unwrap()
            .code,
        "INVALID_ARGUMENT"
    );

    // 4) 验证 Baseline 文件只读保护生效（普通写入被 OS 拒绝），外部清只读后篡改内容必须报 BASELINE_TAMPERED
    let cache_bin = bl.path.join("target/cache.bin");
    assert!(bl.readonly_protected);
    assert!(fs::metadata(&cache_bin).unwrap().permissions().readonly());
    let write_blocked = fs::write(&cache_bin, b"tampered-by-outsider").unwrap_err();
    assert_eq!(write_blocked.kind(), std::io::ErrorKind::PermissionDenied);

    // 验证派生工作空间中恢复的缓存文件已解除只读属性，可正常写入构建产物
    assert!(
        !fs::metadata(wt1.join("target/cache.bin"))
            .unwrap()
            .permissions()
            .readonly()
    );
    fs::write(wt1.join("target/cache.bin"), b"ws-local-write").unwrap();

    clear_readonly(&cache_bin);
    fs::write(&cache_bin, b"tampered-by-outsider").unwrap();
    let mut ws3 = fx.make_workspace(
        &repo,
        "wt-tampered",
        fx.root.join("wt-tampered"),
        auto_opts.mode,
    );
    let tampered_err = profiles::plan(&engine, &repo, &auto_opts, &mut ws3)
        .err()
        .unwrap();
    assert_eq!(tampered_err.code, "BASELINE_TAMPERED");

    // 5) 新提交无匹配 Baseline 时：Auto 回退 Standard，CachedCopy 报 BASELINE_NOT_FOUND
    test_git(&fx.repo, &["add", "src.txt"]);
    test_git(&fx.repo, &["commit", "-qm", "v2"]);
    let repo_v2 = fx.load_repo();
    let mut ws_auto_fb = fx.make_workspace(&repo_v2, "wt-fb", fx.root.join("wt-fb"), Mode::Auto);
    let res = profiles::plan(
        &engine,
        &repo_v2,
        &Options {
            repo: fx.repo.clone(),
            mode: Mode::Auto,
            tasks: vec![".:cargo".into()],
            ..Options::default()
        },
        &mut ws_auto_fb,
    )
    .unwrap();
    assert!(res.is_none());
    assert_eq!(ws_auto_fb.actual_mode, Mode::Standard);
    assert!(
        ws_auto_fb
            .warnings
            .iter()
            .any(|w| w.contains("未找到当前提交对应的受管 Baseline"))
    );

    let err_miss = profiles::plan(&engine, &repo_v2, &auto_opts, &mut ws_auto_fb)
        .err()
        .unwrap();
    assert_eq!(err_miss.code, "BASELINE_NOT_FOUND");
}

#[test]
fn baseline_remove_prune_keep_and_security_guards() {
    let fx = Fixture::new();
    let b1 = fx.capture("dup", vec![".:cargo"], false).unwrap();
    thread::sleep(Duration::from_millis(15));
    let b2 = fx.capture("dup", vec![".:cargo"], false).unwrap();
    thread::sleep(Duration::from_millis(15));
    let b3 = fx.capture("latest", vec![".:cargo"], false).unwrap();
    let b_missing = fx.capture("gone", vec![".:cargo"], false).unwrap();
    let b_replaced = fx.capture("rep", vec![".:cargo"], false).unwrap();
    let b_active = fx.capture("act", vec![".:cargo"], false).unwrap();

    // 同名报错，损坏记录精准报错
    assert_eq!(fx.info("dup").unwrap_err().code, "AMBIGUOUS_TARGET");
    fs::write(fx.root.join("baseline-records/broken.json"), b"{bad").unwrap();
    assert_eq!(fx.info("broken").unwrap_err().code, "PATH_UNSAFE");

    // 构造 Missing 与 IdentityMismatch
    fs::remove_dir_all(&b_missing.path).unwrap();
    fs::remove_dir_all(&b_replaced.path).unwrap();
    fs::create_dir(&b_replaced.path).unwrap();
    fs::write(b_replaced.path.join("foreign.txt"), "keep").unwrap();

    assert_eq!(
        fx.info(&b_missing.baseline_id).unwrap().status,
        BaselineStatus::Missing
    );
    assert_eq!(
        fx.info(&b_replaced.baseline_id).unwrap().status,
        BaselineStatus::IdentityMismatch
    );

    // 身份不符绝不能被 remove 删除
    assert_eq!(
        fx.remove(&b_replaced.baseline_id, false).unwrap_err().code,
        "PATH_UNSAFE"
    );
    assert_eq!(
        fs::read_to_string(b_replaced.path.join("foreign.txt")).unwrap(),
        "keep"
    );

    // 后台线程持有 b_active 排他锁，模拟正在创建/清理
    let (tx_ready, rx_ready) = mpsc::channel();
    let (tx_stop, rx_stop) = mpsc::channel();
    let active_id = b_active.baseline_id.clone();
    let rec_dir_path = fx.root.join("baseline-records");
    let holder = thread::spawn(move || {
        let pin = Chain::open(&rec_dir_path).unwrap();
        let _lock = BaselineLock::try_exclusive(pin.last(), &active_id)
            .unwrap()
            .unwrap();
        tx_ready.send(()).unwrap();
        rx_stop.recv().unwrap();
    });
    rx_ready.recv().unwrap();

    assert_eq!(
        fx.info(&b_active.baseline_id).unwrap().status,
        BaselineStatus::InProgress
    );
    assert_eq!(
        fx.remove(&b_active.baseline_id, false).unwrap_err().code,
        "BASELINE_IN_USE"
    );

    // dry-run remove 不删现场；正式 remove 清除 b1
    let dry_rm = fx.remove(&b1.baseline_id, true).unwrap();
    assert!(dry_rm.dry_run && b1.path.exists());
    let rm = fx.remove(&b1.baseline_id, false).unwrap();
    assert!(rm.directory_removed && rm.record_removed && !b1.path.exists());

    // prune --keep 1：清理 b_missing 和较旧的 ready (b2)，保留最新的 b3，跳过 b_replaced 与 b_active
    let plan = fx.prune(Some(1), true).unwrap();
    assert_eq!(plan.removed, 2);
    assert_eq!(plan.skipped, 2);
    assert!(b2.path.exists());

    let pruned = fx.prune(Some(1), false).unwrap();
    assert_eq!(pruned.removed, 2);
    assert_eq!(pruned.skipped, 2);
    assert_eq!(pruned.failed, 0);
    assert!(!b2.path.exists());
    assert!(
        !fx.root
            .join(format!("baseline-records/{}.json", b_missing.baseline_id))
            .exists()
    );
    assert!(b3.path.exists());
    assert!(b_active.path.exists());
    assert!(b_replaced.path.join("foreign.txt").exists());

    tx_stop.send(()).unwrap();
    holder.join().unwrap();
}

#[test]
fn baseline_record_tampering_path_escape_is_rejected() {
    let fx = Fixture::new();
    let victim_parent = fx._temp.path().join("victim-zone");
    let victim = victim_parent.join("target");
    fs::create_dir_all(&victim).unwrap();
    fs::write(victim.join("important.txt"), "safe").unwrap();
    let victim_id = id(Chain::open(&victim).unwrap().last()).unwrap();

    let rec_dir = fx.root.join("baseline-records");
    fs::create_dir_all(&rec_dir).unwrap();

    // 1) 篡改 project 为绝对路径试图绕过 root.join("baselines").join(project)
    fs::write(
        rec_dir.join("evil-proj.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "baselineId": "evil-proj",
            "path": victim,
            "id": victim_id,
            "project": victim_parent,
            "repo": fx.repo,
            "mainRepo": fx.repo,
            "commit": "deadbeef",
            "state": "failed",
            "entries": []
        }))
        .unwrap(),
    )
    .unwrap();

    // 2) 篡改 entry.path 为绝对路径或路径穿越
    fs::write(
        rec_dir.join("evil-entry.json"),
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "baselineId": "evil-entry",
            "path": fx.root.join("baselines").join(&fx.project_key).join("evil-entry"),
            "id": victim_id,
            "project": fx.project_key,
            "repo": fx.repo,
            "mainRepo": fx.repo,
            "commit": "deadbeef",
            "state": "ready",
            "entries": [{
                "tasks": [".:cargo"],
                "path": victim,
                "id": victim_id,
                "signature": "abc",
                "logicalBytes": 1,
                "clonedBytes": 0,
                "writtenBytes": 1
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let listed = list_baselines_in_root(&fx.root, &fx.volume, None, None).unwrap();
    assert!(listed.baselines.is_empty());
    assert_eq!(listed.errors.len(), 2);

    // prune --all 绝不能删除受管目录外的 victim
    let pruned = prune_baselines_in_root(
        &fx.root,
        &fx.volume,
        None,
        None,
        &BaselinePruneOptions {
            repo: fx.repo.clone(),
            all: true,
            keep: None,
            dry_run: false,
            cancel: CancelToken::default(),
        },
    )
    .unwrap();
    assert_eq!(pruned.removed, 0);
    assert_eq!(
        fs::read_to_string(victim.join("important.txt")).unwrap(),
        "safe"
    );
}

#[test]
fn baseline_rwlock_blocks_delete_while_reading_and_allows_concurrent_readers() {
    let fx = Fixture::new();
    let bl = fx.capture("shared", vec![".:cargo"], false).unwrap();
    let repo = fx.load_repo();
    let engine = Engine::new();

    // 两个 workspace create 并发规划并持有同一 Baseline 共享读锁
    let opts = Options {
        repo: fx.repo.clone(),
        mode: Mode::CachedCopy,
        baseline: Some("shared".into()),
        ..Options::default()
    };
    let mut ws1 = fx.make_workspace(&repo, "r", fx.root.join(operation_id()), Mode::CachedCopy);
    let mut ws2 = fx.make_workspace(&repo, "r", fx.root.join(operation_id()), Mode::CachedCopy);
    let src1 = profiles::plan(&engine, &repo, &opts, &mut ws1).unwrap();
    let src2 = profiles::plan(&engine, &repo, &opts, &mut ws2).unwrap();
    assert!(src1.is_some() && src2.is_some());

    // 读锁持有期间，list 仍将其视为 Ready（非写锁占用），但 remove 报 BASELINE_IN_USE、prune 跳过
    let info = fx.info(&bl.baseline_id).unwrap();
    assert_eq!(info.status, BaselineStatus::Ready);

    let rm_err = fx.remove(&bl.baseline_id, false).unwrap_err();
    assert_eq!(rm_err.code, "BASELINE_IN_USE");

    let pruned = fx.prune(Some(0), false).unwrap();
    assert_eq!(pruned.removed, 0);
    assert_eq!(pruned.skipped, 1);
    assert!(bl.path.exists());

    // 释放全部读锁后可正常删除
    drop(src1);
    drop(src2);
    let rm = fx.remove(&bl.baseline_id, false).unwrap();
    assert!(rm.directory_removed && rm.record_removed);
}

#[test]
fn baseline_matching_prefers_full_coverage_supports_alias_and_auto_without_trust() {
    let fx = Fixture::new();
    fs::write(
        fx.repo.join(".yug-workspace.toml"),
        "version=1\n[[task]]\nid='build'\nroot='.'\ncommand=['cargo','build']\ninherit=['target']\nrequired=true\n",
    )
    .unwrap();
    test_git(&fx.repo, &["add", ".yug-workspace.toml"]);
    test_git(&fx.repo, &["commit", "-qm", "add config"]);

    // 较旧的 full 基线覆盖 cargo + npm；较新的 partial 基线仅覆盖 cargo（且用自定义任务 build 捕获）
    let full = fx.capture("full", vec![".:cargo", ".:npm"], false).unwrap();
    thread::sleep(Duration::from_millis(15));
    let repo = fx.load_repo();
    let engine = Engine::new();
    let partial = create_baseline_with_layout(
        &engine,
        &repo,
        fx.init_info(),
        &BaselineCreateOptions {
            repo: fx.repo.clone(),
            name: Some("partial".into()),
            mode: Mode::CachedCopy,
            tasks: vec!["build".into()],
            source: None,
            source_stable: true,
            trust_config: true,
            ..BaselineCreateOptions::default()
        },
        false,
    )
    .unwrap();

    // 1) 同时请求 cargo 和 npm：全覆盖的旧基线 full 必须胜过部分覆盖的新基线 partial
    let mut ws_both = fx.make_workspace(&repo, "m", fx.root.join(operation_id()), Mode::CachedCopy);
    let _src = profiles::plan(
        &engine,
        &repo,
        &Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into(), ".:npm".into()],
            ..Options::default()
        },
        &mut ws_both,
    )
    .unwrap();
    assert_eq!(
        ws_both.baseline_id.as_deref(),
        Some(full.baseline_id.as_str())
    );
    assert_eq!(ws_both.transfers.len(), 2);

    // 2) 用自定义任务 build（inherit = target）可自动匹配路径，优先最新覆盖 target 的 partial
    let mut ws_alias =
        fx.make_workspace(&repo, "m", fx.root.join(operation_id()), Mode::CachedCopy);
    let _src = profiles::plan(
        &engine,
        &repo,
        &Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            tasks: vec!["build".into()],
            trust_config: true,
            ..Options::default()
        },
        &mut ws_alias,
    )
    .unwrap();
    assert_eq!(
        ws_alias.baseline_id.as_deref(),
        Some(partial.baseline_id.as_str())
    );

    // 3) 未传 --trust-config 且未传 --task 时，Mode::Auto 不应因 partial.tasks=["build"] 崩溃
    let mut ws_auto = fx.make_workspace(&repo, "m", fx.root.join(operation_id()), Mode::Auto);
    let _src = profiles::plan(
        &engine,
        &repo,
        &Options {
            repo: fx.repo.clone(),
            mode: Mode::Auto,
            allow_copy: true,
            ..Options::default()
        },
        &mut ws_auto,
    )
    .unwrap();
    assert_eq!(ws_auto.actual_mode, Mode::CachedCopy);
    assert_eq!(
        ws_auto.baseline_id.as_deref(),
        Some(full.baseline_id.as_str())
    );
}

#[test]
fn baseline_partial_cancellation_preserves_completed_entries_and_prunes_cleanly() {
    use std::sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    };
    let fx = Fixture::new();
    let repo = fx.load_repo();
    static CANCEL: OnceLock<CancelToken> = OnceLock::new();
    static VALIDATED: AtomicUsize = AtomicUsize::new(0);
    let opts = BaselineCreateOptions {
        repo: fx.repo.clone(),
        name: Some("cancelled".into()),
        mode: Mode::CachedCopy,
        tasks: vec![".:cargo".into(), ".:npm".into()],
        source: None,
        source_stable: true,
        progress: Some(|p| {
            // 第 1 条缓存完成发布与冻结签名后，在第 2 条进入 validate 阶段时触发取消
            if p.stage == "validate" && VALIDATED.fetch_add(1, Ordering::SeqCst) == 1 {
                CANCEL.get().unwrap().cancel();
            }
        }),
        ..BaselineCreateOptions::default()
    };
    let _ = CANCEL.set(opts.cancel.clone());
    let err = create_baseline_with_layout(&Engine::new(), &repo, fx.init_info(), &opts, false)
        .unwrap_err();
    assert_eq!(err.code, "CANCELLED");
    let data = err.data.unwrap();
    let bl_id = data["baseline"]["baselineId"].as_str().unwrap().to_owned();

    // 失败记录应保留第 1 条已完成条目，状态为 Incomplete，且可被 prune 清理
    let info = fx.info(&bl_id).unwrap();
    assert_eq!(info.status, BaselineStatus::Incomplete);
    assert_eq!(info.record_state, RecordState::Cancelled);
    assert_eq!(info.entries.len(), 1);
    assert!(info.total_logical_bytes > 0);

    let pruned = fx.prune(None, false).unwrap();
    assert_eq!(pruned.removed, 1);
    assert!(!info.path.exists());
}

#[test]
fn baseline_recover_cleans_incomplete_missing_and_orphans_while_protecting_ready_locked_and_mismatch()
 {
    let fx = Fixture::new();
    let ready = fx.capture("ready", vec![".:cargo"], false).unwrap();
    let failed = fx.capture("failed", vec![".:cargo"], false).unwrap();
    let creating = fx.capture("creating", vec![".:cargo"], false).unwrap();
    let read_locked = fx.capture("readlocked", vec![".:cargo"], false).unwrap();
    let missing = fx.capture("missing", vec![".:cargo"], false).unwrap();
    let mismatched = fx.capture("mismatch", vec![".:cargo"], false).unwrap();

    let rec_dir_path = fx.root.join("baseline-records");
    let rec_pin = Chain::open(&rec_dir_path).unwrap();
    let rewrite_state = |bl_id: &str, state: RecordState| {
        let fname = baseline_record_file(bl_id).unwrap();
        let mut rec = read_baseline_record(rec_pin.last(), &fname).unwrap();
        rec.state = state;
        save_baseline_record(rec_pin.last(), &rec, true).unwrap();
    };

    rewrite_state(&failed.baseline_id, RecordState::Failed);
    rewrite_state(&creating.baseline_id, RecordState::Creating);
    rewrite_state(&read_locked.baseline_id, RecordState::Failed);

    // 构造 Missing 与 IdentityMismatch
    fs::remove_dir_all(&missing.path).unwrap();
    fs::remove_dir_all(&mismatched.path).unwrap();
    fs::create_dir(&mismatched.path).unwrap();
    fs::write(mismatched.path.join("foreign.txt"), "keep-me").unwrap();

    // 在 baselines/<project> 下放置合法操作 ID 格式的孤立临时目录/文件、同前缀用户目录与未知用户目录
    let project_dir = fx.root.join("baselines").join(&fx.project_key);
    let orphan_dir = project_dir.join(".yugfs-2b3c-18f43a2edfa0ccc4-1");
    fs::create_dir_all(orphan_dir.join("nested")).unwrap();
    fs::write(orphan_dir.join("nested/data.bin"), b"part").unwrap();
    let orphan_file = project_dir.join(".yugfs-2b3c-18f43a2edfa0ccc4-2");
    fs::write(&orphan_file, b"tmp").unwrap();
    let same_prefix_user = project_dir.join(".yugfs-backup");
    fs::create_dir_all(&same_prefix_user).unwrap();
    fs::write(same_prefix_user.join("backup.txt"), "keep-backup").unwrap();
    let unknown_dir = project_dir.join("unknown-user-dir");
    fs::create_dir_all(&unknown_dir).unwrap();
    fs::write(unknown_dir.join("keep.txt"), "user").unwrap();

    // 持有 read_locked 的共享读锁，模拟正在被 workspace create 读取
    let shared_lock = BaselineLock::try_shared(rec_pin.last(), &read_locked.baseline_id)
        .unwrap()
        .unwrap();

    // 定向恢复 Ready -> INVALID_ARGUMENT；定向恢复 IdentityMismatch -> PATH_UNSAFE；
    // 定向恢复持读锁项 -> BASELINE_IN_USE
    assert_eq!(
        fx.recover(Some(&ready.baseline_id), false)
            .unwrap_err()
            .code,
        "INVALID_ARGUMENT"
    );
    assert_eq!(
        fx.recover(Some(&mismatched.baseline_id), false)
            .unwrap_err()
            .code,
        "PATH_UNSAFE"
    );
    assert_eq!(
        fx.recover(Some(&read_locked.baseline_id), false)
            .unwrap_err()
            .code,
        "BASELINE_IN_USE"
    );

    // dry-run 预览：计划清理 failed、creating、missing 以及 2 个孤立 .yugfs-*；跳过 read_locked 与 mismatched；忽略 ready
    let dry = fx.recover(None, true).unwrap();
    assert_eq!(dry.recovered, 5);
    assert_eq!(dry.skipped, 2);
    assert_eq!(dry.failed, 0);
    assert!(failed.path.exists() && creating.path.exists());
    assert!(orphan_dir.exists() && orphan_file.exists());

    // 正式批量恢复
    let run = fx.recover(None, false).unwrap();
    assert_eq!(run.recovered, 5);
    assert_eq!(run.skipped, 2);
    assert_eq!(run.failed, 0);

    // failed / creating / missing / 孤立 .yugfs-* 均已安全清理
    assert!(!failed.path.exists());
    assert!(
        !rec_dir_path
            .join(format!("{}.json", failed.baseline_id))
            .exists()
    );
    assert!(!creating.path.exists());
    assert!(
        !rec_dir_path
            .join(format!("{}.json", creating.baseline_id))
            .exists()
    );
    assert!(
        !rec_dir_path
            .join(format!("{}.json", missing.baseline_id))
            .exists()
    );
    assert!(!orphan_dir.exists());
    assert!(!orphan_file.exists());

    // Ready、持读锁项、IdentityMismatch 与未知目录全部完好无损
    assert!(ready.path.exists());
    assert!(
        rec_dir_path
            .join(format!("{}.json", ready.baseline_id))
            .exists()
    );
    assert!(read_locked.path.exists());
    assert!(
        rec_dir_path
            .join(format!("{}.json", read_locked.baseline_id))
            .exists()
    );
    assert_eq!(
        fs::read_to_string(mismatched.path.join("foreign.txt")).unwrap(),
        "keep-me"
    );
    assert_eq!(
        fs::read_to_string(unknown_dir.join("keep.txt")).unwrap(),
        "user"
    );
    assert_eq!(
        fs::read_to_string(same_prefix_user.join("backup.txt")).unwrap(),
        "keep-backup"
    );

    // 释放读锁后，定向恢复 read_locked 成功清理
    drop(shared_lock);
    let recovered_single = fx.recover(Some(&read_locked.baseline_id), false).unwrap();
    assert_eq!(recovered_single.recovered, 1);
    assert!(!read_locked.path.exists());

    // 存在损坏记录时必须暂停孤立临时残留清理，防止保护名单不完整导致误删。
    let orphan_after = project_dir.join(".yugfs-2b3c-18f43a2edfa0ccc4-9");
    fs::create_dir_all(&orphan_after).unwrap();
    let corrupt_rec = rec_dir_path.join("corrupt.json");
    fs::write(&corrupt_rec, b"{broken").unwrap();
    let blocked = fx.recover(None, false).unwrap();
    assert!(!blocked.errors.is_empty());
    assert!(orphan_after.exists(), "存在损坏记录时不得清理孤立临时目录");
    assert!(same_prefix_user.join("backup.txt").exists());
    fs::remove_file(&corrupt_rec).unwrap();
    let cleaned = fx.recover(None, false).unwrap();
    assert_eq!(cleaned.recovered, 1);
    assert!(!orphan_after.exists());
    assert!(same_prefix_user.join("backup.txt").exists());
    assert!(
        !rec_dir_path
            .join(format!("{}.json", read_locked.baseline_id))
            .exists()
    );
}

#[test]
fn baseline_cargo_internal_hardlinks_and_tamper_rejection() {
    let fx = Fixture::new();
    // 在 Cargo target 内构造典型的成对硬链接产物，并在 npm node_modules 内构造树内硬链接作为对照。
    fs::create_dir_all(fx.repo.join("target/release/deps")).unwrap();
    let dep = fx.repo.join("target/release/deps/demo-123.exe");
    let top = fx.repo.join("target/release/demo.exe");
    fs::write(&dep, vec![0x33u8; 8192]).unwrap();
    fs::hard_link(&dep, &top).unwrap();

    fs::create_dir_all(fx.repo.join("node_modules/pkg")).unwrap();
    let npm_a = fx.repo.join("node_modules/pkg/a.js");
    let npm_b = fx.repo.join("node_modules/pkg/b.js");
    fs::write(&npm_a, vec![0x44u8; 8192]).unwrap();
    fs::hard_link(&npm_a, &npm_b).unwrap();

    let engine = Engine::new();
    let repo_obj = fx.load_repo();

    // 1) 非 Cargo（npm）即使树内硬链接闭环也必须继续拒绝。
    let npm_err = create_baseline_with_layout(
        &engine,
        &repo_obj,
        fx.init_info(),
        &BaselineCreateOptions {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            tasks: vec![".:npm".into()],
            source_stable: true,
            ..BaselineCreateOptions::default()
        },
        false,
    )
    .unwrap_err();
    assert_eq!(npm_err.code, "UNSUPPORTED_FILE", "{npm_err:?}");

    // 2) Cargo target 树内闭环硬链接成功捕获为独立单链接 Baseline。
    let bl = create_baseline_with_layout(
        &engine,
        &repo_obj,
        fx.init_info(),
        &BaselineCreateOptions {
            repo: fx.repo.clone(),
            name: Some("cargo-hl".into()),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into()],
            source_stable: true,
            ..BaselineCreateOptions::default()
        },
        false,
    )
    .unwrap();
    assert!(bl.ready);
    assert!(bl.path.join("target/release/demo.exe").exists());
    assert!(bl.path.join("target/release/deps/demo-123.exe").exists());

    // 3) 正常从受管 Baseline 继承到工作空间通过。
    let make_ws = |id_name: &str| {
        let mut ws = fx.make_workspace(
            &repo_obj,
            id_name,
            fx.root
                .join("workspaces")
                .join(&fx.project_key)
                .join(id_name),
            Mode::CachedCopy,
        );
        ws.workspace_id = id_name.into();
        ws
    };
    let opts = Options {
        repo: fx.repo.clone(),
        mode: Mode::CachedCopy,
        tasks: vec![".:cargo".into()],
        baseline: Some(bl.baseline_id.clone()),
        ..Options::default()
    };
    let mut ws = make_ws("ws-hl-ok");
    let src = profiles::plan(&engine, &repo_obj, &opts, &mut ws).unwrap();
    assert!(src.is_some());
    drop(src);

    // 4) 若事后在受管 Baseline 内人为新增硬链接，完整性校验必须立刻判定为 BASELINE_TAMPERED。
    fs::hard_link(
        bl.path.join("target/release/demo.exe"),
        bl.path.join("target/release/tampered-link.exe"),
    )
    .unwrap();
    let mut ws2 = make_ws("ws-hl-tamper");
    let tamper_err = profiles::plan(&engine, &repo_obj, &opts, &mut ws2).unwrap_err();
    assert_eq!(tamper_err.code, "BASELINE_TAMPERED", "{tamper_err:?}");
}

#[test]
fn baseline_detects_same_size_same_timestamp_content_tampering() {
    let fx = Fixture::new();
    let engine = Engine::new();
    let bl = fx.capture("integrity", vec![".:cargo"], false).unwrap();
    assert!(bl.ready);
    assert!(bl.readonly_protected);
    assert_eq!(bl.immutability_mode, BASELINE_IMMUTABILITY_MODE);
    assert!(bl.entries[0].content_digest.is_some());
    assert_eq!(bl.entries[0].file_count, Some(1));

    // 篡改前深度完整性校验通过
    let verified_ok = fx.info_verified(&bl.baseline_id).unwrap();
    assert_eq!(verified_ok.status, BaselineStatus::Ready);
    assert_eq!(verified_ok.integrity_verified, Some(true));
    let report_ok = fx.verify(&bl.baseline_id).unwrap();
    assert!(report_ok.intact);

    // 外部清除只读、以相同字节长度（15 B）覆盖内容并精确回写 mtime/atime 与只读属性
    let target_file = bl.path.join("target/cache.bin");
    let tampered_bytes = b"TAMPER-cargo-v1"; // 与 "cached-cargo-v1" 同为 15 字节
    overwrite_same_size_preserve_timestamps_and_readonly(&target_file, tampered_bytes);

    // 1) baseline info --verify 必须检出 Tampered 状态
    let verified_bad = fx.info_verified(&bl.baseline_id).unwrap();
    assert_eq!(verified_bad.status, BaselineStatus::Tampered);
    assert_eq!(verified_bad.integrity_verified, Some(false));
    assert!(!verified_bad.entries_intact);

    // 2) verify_baseline_integrity 必须返回 BASELINE_TAMPERED
    let verify_err = fx.verify(&bl.baseline_id).unwrap_err();
    assert_eq!(verify_err.code, "BASELINE_TAMPERED");

    // 3) 派生工作空间（显式 --baseline 与自动匹配）均必须拒绝使用并返回 BASELINE_TAMPERED
    let repo = fx.load_repo();
    for explicit in [Some(bl.baseline_id.clone()), None] {
        let mut ws = fx.make_workspace(
            &repo,
            "ws-tamper",
            fx.root.join(operation_id()),
            Mode::CachedCopy,
        );
        let err = profiles::plan(
            &engine,
            &repo,
            &Options {
                repo: fx.repo.clone(),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into()],
                baseline: explicit,
                ..Options::default()
            },
            &mut ws,
        )
        .err()
        .unwrap();
        assert_eq!(err.code, "BASELINE_TAMPERED");
    }

    // 4) 即使已篡改且带只读属性，显式 baseline remove 仍可安全清理
    let rm = fx.remove(&bl.baseline_id, false).unwrap();
    assert!(rm.directory_removed && rm.record_removed && !bl.path.exists());
}

#[test]
fn baseline_legacy_record_without_content_digest_warns_and_preserves_signature_guard() {
    let fx = Fixture::new();
    let engine = Engine::new();
    let bl = fx.capture("legacy", vec![".:cargo"], false).unwrap();

    // 模拟旧版 Baseline 记录（剥离 contentDigest 与 fileCount）
    let rec_dir = Chain::open(&fx.root.join("baseline-records")).unwrap();
    let fname = baseline_record_file(&bl.baseline_id).unwrap();
    let mut rec = read_baseline_record(rec_dir.last(), &fname).unwrap();
    rec.entries[0].content_digest = None;
    rec.entries[0].file_count = None;
    save_baseline_record(rec_dir.last(), &rec, true).unwrap();

    let repo = fx.load_repo();
    let mut ws = fx.make_workspace(
        &repo,
        "ws-legacy",
        fx.root.join(operation_id()),
        Mode::CachedCopy,
    );
    let src = profiles::plan(
        &engine,
        &repo,
        &Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into()],
            baseline: Some(bl.baseline_id.clone()),
            ..Options::default()
        },
        &mut ws,
    )
    .unwrap();
    assert!(src.is_some());
    assert!(
        ws.warnings
            .iter()
            .any(|w| w.contains("旧版记录") && w.contains("缺少内容哈希摘要"))
    );
}

#[test]
fn baseline_create_blocks_active_cargo_lock_and_mid_capture_mutation_with_clean_staging() {
    use std::sync::{Mutex, OnceLock};

    let fx = Fixture::new();
    let engine = Engine::new();
    let repo = fx.load_repo();

    // 1) 源缓存持有 .cargo-lock 排他锁时，baseline create 必须立刻拦截且不留目录/暂存残留
    {
        let target_pin = Chain::open(&fx.repo.join("target")).unwrap();
        let lock_file = open_lock_file(target_pin.last(), ".cargo-lock", true).unwrap();
        assert!(try_lock_file(&lock_file, true).unwrap());
        let err = create_baseline_with_layout(
            &engine,
            &repo,
            fx.init_info(),
            &BaselineCreateOptions {
                repo: fx.repo.clone(),
                name: Some("locked".into()),
                mode: Mode::CachedCopy,
                tasks: vec![".:cargo".into()],
                source_stable: true,
                ..BaselineCreateOptions::default()
            },
            false,
        )
        .unwrap_err();
        assert_eq!(err.code, "FILE_IN_USE");
        assert!(!fx.root.join("baselines").exists());
    }

    // 2) 采集传输期间修改源目录内容，必须返回 SOURCE_CHANGED 并彻底清理 .yugfs-* 暂存目录
    fs::write(fx.repo.join("target/second.bin"), b"second-file-v1").unwrap();
    static MUTATE_TARGET: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
    let slot = MUTATE_TARGET.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap() = Some(fx.repo.join("target/cache.bin"));

    let err = create_baseline_with_layout(
        &engine,
        &repo,
        fx.init_info(),
        &BaselineCreateOptions {
            repo: fx.repo.clone(),
            name: Some("mutated".into()),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into()],
            source_stable: true,
            progress: Some(|p| {
                if p.stage == "transfer"
                    && let Some(target_file) =
                        MUTATE_TARGET.get().and_then(|m| m.lock().unwrap().take())
                {
                    let _ = fs::write(target_file, b"MUTATED-DURING-CAPTURE!");
                }
            }),
            ..BaselineCreateOptions::default()
        },
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "SOURCE_CHANGED", "{err:?}");

    // 核对 Baseline 目录下没有任何 .yugfs-* 暂存目录残留
    let bl_path = PathBuf::from(
        err.data.as_ref().unwrap()["baseline"]["path"]
            .as_str()
            .unwrap(),
    );
    if bl_path.exists() {
        for entry in fs::read_dir(&bl_path).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !name.starts_with(".yugfs-"),
                "失败后不应残留暂存目录：{name}"
            );
        }
    }
}

#[test]
fn workspace_create_explicit_baseline_still_enforces_same_commit() {
    let fx = Fixture::new();
    let engine = Engine::new();
    let bl = fx.capture("commit-v1", vec![".:cargo"], false).unwrap();

    // 仅修改源码 src.txt 并提交 v2（Cargo.lock 未变），验证 workspace create --baseline 仍严格拒绝跨提交
    fs::write(fx.repo.join("src.txt"), "v2-only-source-change\n").unwrap();
    test_git(&fx.repo, &["add", "src.txt"]);
    test_git(&fx.repo, &["commit", "-qm", "v2"]);

    let repo_v2 = fx.load_repo();
    let mut ws = fx.make_workspace(
        &repo_v2,
        "ws-cross-commit",
        fx.root.join("ws-cross-commit"),
        Mode::CachedCopy,
    );
    let err = profiles::plan(
        &engine,
        &repo_v2,
        &Options {
            repo: fx.repo.clone(),
            mode: Mode::CachedCopy,
            tasks: vec![".:cargo".into()],
            baseline: Some(bl.baseline_id.clone()),
            ..Options::default()
        },
        &mut ws,
    )
    .err()
    .unwrap();
    assert_eq!(err.code, "SOURCE_CHANGED");
}
