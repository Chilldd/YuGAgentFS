use super::{
    SNAPSHOT_FORMAT_VERSION, SnapshotCaptureScope, SnapshotCreateOptions, SnapshotPruneOptions,
    SnapshotRecoverOptions, SnapshotRemoveOptions, SnapshotRestoreOptions, SnapshotStatus,
    create::create_snapshot_with_layout,
    inspect::{list_snapshots_in_root, snapshot_info_in_root},
    record::{
        SNAPSHOT_DATA_BUCKET, SNAPSHOT_RECORDS_DIR, read_snapshot_manifest, save_snapshot_manifest,
        snapshot_record_file,
    },
    recovery::recover_snapshots_in_root,
    remove::{prune_snapshots_in_root, remove_snapshot_in_root},
    resolve::restore_snapshot_with_layout,
};
use crate::{
    CancelToken, Engine, operation_id,
    storage::platform::{Chain, basic, capabilities, local},
    workspace::{
        Initialization,
        immutable::{ImmutableLock, VerifyMode},
        lifecycle::RecordState,
    },
};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

struct TempArea {
    dir: PathBuf,
}

impl TempArea {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("yugfs-snap-test-{tag}-{}", operation_id()));
        fs::create_dir_all(&base).unwrap();
        let norm = local(&base).unwrap();
        Self { dir: norm }
    }

    fn path(&self) -> &Path {
        &self.dir
    }

    fn mgmt(&self) -> Initialization {
        let root = self.dir.join(".yug-root");
        fs::create_dir_all(&root).unwrap();
        let chain = Chain::open(&root).unwrap();
        let volume = capabilities(chain.last()).unwrap().volume;
        Initialization {
            volume,
            root,
            needs_init: false,
            initialized: true,
        }
    }
}

impl Drop for TempArea {
    fn drop(&mut self) {
        clear_tree_ro_best_effort(&self.dir);
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn clear_tree_ro_best_effort(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                clear_tree_ro_best_effort(&p);
            }
            clear_readonly(&p);
        }
    }
    clear_readonly(dir);
}

fn set_readonly(path: &Path) {
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_READONLY, SetFileAttributesW};
    use windows::core::HSTRING;
    unsafe {
        SetFileAttributesW(&HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_READONLY).unwrap();
    }
}

fn clear_readonly(path: &Path) {
    use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, SetFileAttributesW};
    use windows::core::HSTRING;
    unsafe {
        let _ = SetFileAttributesW(&HSTRING::from(path.as_os_str()), FILE_ATTRIBUTE_NORMAL);
    }
}

fn is_readonly(path: &Path) -> bool {
    fs::metadata(path).unwrap().permissions().readonly()
}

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

fn overwrite_same_size_preserve_timestamps_and_readonly(path: &Path, replacement: &[u8]) {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_READONLY, FILE_BASIC_INFO, FileBasicInfo, SetFileInformationByHandle,
    };

    let orig_meta = fs::metadata(path).unwrap();
    assert_eq!(orig_meta.len() as usize, replacement.len());
    let orig_handle = OpenOptions::new().read(true).open(path).unwrap();
    let orig_basic = basic(&orig_handle).unwrap();
    drop(orig_handle);

    clear_readonly(path);
    {
        let mut f = OpenOptions::new().write(true).open(path).unwrap();
        f.write_all(replacement).unwrap();
        f.sync_all().unwrap();
        let restore = FILE_BASIC_INFO {
            CreationTime: orig_basic.CreationTime,
            LastAccessTime: orig_basic.LastAccessTime,
            LastWriteTime: orig_basic.LastWriteTime,
            ChangeTime: orig_basic.ChangeTime,
            FileAttributes: orig_basic.FileAttributes | FILE_ATTRIBUTE_READONLY.0,
        };
        unsafe {
            SetFileInformationByHandle(
                HANDLE(f.as_raw_handle()),
                FileBasicInfo,
                (&restore as *const FILE_BASIC_INFO).cast(),
                size_of_val(&restore) as _,
            )
            .unwrap();
        }
    }
}

#[test]
fn snapshot_requires_source_stable_flag() {
    let area = TempArea::new("require-stable");
    let mgmt = area.mgmt();
    let src = area.path().join("plain-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"hello").unwrap();

    let engine = Engine::new();
    let err = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src,
            name: Some("v1".into()),
            source_stable: false,
            allow_copy: true,
            ..Default::default()
        },
        mgmt,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "INVALID_ARGUMENT");
}

#[test]
fn snapshot_plain_dir_lifecycle_readonly_distinction_and_source_deletion_isolation() {
    let area = TempArea::new("plain-lifecycle");
    let mgmt = area.mgmt();
    let src = area.path().join("project-plain");
    fs::create_dir_all(src.join("nested")).unwrap();
    fs::write(src.join("normal.txt"), b"normal-content-12345").unwrap();
    let orig_ro = src.join("nested").join("orig_ro.txt");
    fs::write(&orig_ro, b"readonly-content-67890").unwrap();
    set_readonly(&orig_ro);
    // 敏感文件应被过滤，不进入 Snapshot。
    fs::write(src.join(".env"), b"SECRET=1").unwrap();
    fs::write(src.join("private.key"), b"KEYDATA").unwrap();
    fs::create_dir_all(src.join("nested/path/.aws")).unwrap();
    fs::write(src.join("nested/path/.aws/config"), b"secret").unwrap();

    let engine = Engine::new();
    let snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src.clone(),
            name: Some("v1".into()),
            scope: SnapshotCaptureScope::SafeDefault,
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();

    assert!(snap.ready);
    assert!(!snap.manifest.path.join("tree/nested/path/.aws").exists());
    assert_eq!(snap.manifest.format_version, SNAPSHOT_FORMAT_VERSION);
    assert!(!snap.manifest.is_git_repo);
    assert_eq!(snap.manifest.file_count, 2);
    assert_eq!(
        snap.manifest.file_semantics.original_readonly_paths,
        vec!["nested/orig_ro.txt".to_owned()]
    );
    // Snapshot 内部保护：两个文件在快照中都应为只读。
    assert!(is_readonly(
        &snap.manifest.path.join("tree").join("normal.txt")
    ));
    assert!(is_readonly(
        &snap
            .manifest
            .path
            .join("tree")
            .join("nested")
            .join("orig_ro.txt")
    ));
    // 敏感文件未进入 Snapshot。
    assert!(!snap.manifest.path.join("tree").join(".env").exists());
    assert!(!snap.manifest.path.join("tree").join("private.key").exists());

    // list & info(verify=true) 均正常。
    let list = list_snapshots_in_root(&mgmt.root, &mgmt.volume, None, Some(mgmt.clone())).unwrap();
    assert_eq!(list.snapshots.len(), 1);
    let info = snapshot_info_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        "v1",
        true,
        VerifyMode::FullSha256,
    )
    .unwrap();
    assert_eq!(info.status, SnapshotStatus::Ready);
    assert_eq!(info.integrity_verified, Some(true));

    // 删除源目录后，依然可以从 Snapshot 恢复多个独立副本。
    clear_tree_ro_best_effort(&src);
    fs::remove_dir_all(&src).unwrap();

    let restored_a = area.path().join("restored-a");
    let restored_b = area.path().join("restored-b");
    let res_a = restore_snapshot_with_layout(
        &engine,
        &SnapshotRestoreOptions {
            target: "v1".into(),
            path: Some(restored_a.clone()),
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        None,
        false,
    )
    .unwrap();
    assert_eq!(res_a.snapshot_id, snap.manifest.snapshot_id);
    let _res_b = restore_snapshot_with_layout(
        &engine,
        &SnapshotRestoreOptions {
            target: snap.manifest.snapshot_id.clone(),
            path: Some(restored_b.clone()),
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        None,
        false,
    )
    .unwrap();

    // 验证原始只读属性与保护只读属性正确区分：
    // normal.txt 在目标中可写，nested/orig_ro.txt 恢复为只读。
    assert!(!is_readonly(&restored_a.join("normal.txt")));
    assert!(is_readonly(&restored_a.join("nested").join("orig_ro.txt")));

    // 两个恢复目录独立修改互不影响。
    fs::write(restored_a.join("normal.txt"), b"modified-by-a").unwrap();
    assert_eq!(
        fs::read(restored_b.join("normal.txt")).unwrap(),
        b"normal-content-12345"
    );

    // 恢复到已存在目录必须拒绝（不覆盖现有用户文件）。
    let dup_err = restore_snapshot_with_layout(
        &engine,
        &SnapshotRestoreOptions {
            target: "v1".into(),
            path: Some(restored_a.clone()),
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(dup_err.code, "ALREADY_EXISTS");

    // 删除 Snapshot 后，已恢复目录继续正常运行。
    let removed = remove_snapshot_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        &SnapshotRemoveOptions {
            repo: area.path().to_path_buf(),
            target: "v1".into(),
            all: true,
            dry_run: false,
            cancel: CancelToken::default(),
        },
    )
    .unwrap();
    assert!(removed.directory_removed);
    assert!(removed.record_removed);
    assert!(!snap.manifest.path.exists());
    assert_eq!(
        fs::read(restored_a.join("normal.txt")).unwrap(),
        b"modified-by-a"
    );
    assert_eq!(
        fs::read(restored_b.join("nested").join("orig_ro.txt")).unwrap(),
        b"readonly-content-67890"
    );
}

#[test]
fn snapshot_detects_same_size_content_and_manifest_tampering_even_under_fast_trusted() {
    let area = TempArea::new("tamper");
    let mgmt = area.mgmt();
    let src = area.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("data.bin"), b"ABCDEF1234567890").unwrap();

    let engine = Engine::new();
    let snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src,
            name: Some("s1".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();

    // 1. 同大小同时间戳篡改文件内容（且恢复只读位）。
    let target_file = snap.manifest.path.join("tree").join("data.bin");
    overwrite_same_size_preserve_timestamps_and_readonly(&target_file, b"ZZZZZZ1234567890");

    // FastTrusted 必须自动回退 FullSha256 并检出篡改！
    let info = snapshot_info_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        "s1",
        true,
        VerifyMode::FastTrusted,
    )
    .unwrap();
    assert_eq!(info.status, SnapshotStatus::Tampered);
    assert_eq!(info.integrity_verified, Some(false));
    assert!(info.integrity.as_ref().unwrap().fallback_to_full);

    // 恢复必须直接报 SNAPSHOT_TAMPERED 拒绝使用。
    let err = restore_snapshot_with_layout(
        &engine,
        &SnapshotRestoreOptions {
            target: "s1".into(),
            path: Some(area.path().join("out")),
            allow_copy: true,
            verify_mode: VerifyMode::FastTrusted,
            ..Default::default()
        },
        mgmt.clone(),
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "SNAPSHOT_TAMPERED");

    // 2. 篡改清单核心字段（如 name），manifest_digest 必须检出！
    let rec_dir = Chain::open(&mgmt.root.join(SNAPSHOT_RECORDS_DIR)).unwrap();
    let fname = snapshot_record_file(&snap.manifest.snapshot_id).unwrap();
    let mut rec = read_snapshot_manifest(rec_dir.last(), &fname).unwrap();
    rec.name = "hijacked".into();
    save_snapshot_manifest(rec_dir.last(), &rec, true).unwrap();

    let info2 = snapshot_info_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        &snap.manifest.snapshot_id,
        true,
        VerifyMode::FullSha256,
    )
    .unwrap();
    assert_eq!(info2.status, SnapshotStatus::Tampered);
    assert!(!info2.integrity.as_ref().unwrap().manifest_digest_ok);
}

#[test]
fn snapshot_git_repo_pins_commit_restores_worktree_and_unpins_on_remove() {
    let area = TempArea::new("git-pin");
    let mgmt = area.mgmt();
    let repo = area.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    test_git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("tracked.txt"), b"v1").unwrap();
    test_git(&repo, &["add", "."]);
    test_git(&repo, &["commit", "-m", "initial"]);

    // 创建孤立提交（无分支指向），并写入未提交修改。
    test_git(&repo, &["checkout", "--detach"]);
    fs::write(repo.join("tracked.txt"), b"detached-commit").unwrap();
    test_git(&repo, &["add", "."]);
    test_git(&repo, &["commit", "-m", "detached"]);
    let detached_oid = test_git(&repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("untracked.txt"), b"local-extra").unwrap();

    let engine = Engine::new();
    let snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: repo.clone(),
            name: Some("git-v1".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();

    assert!(snap.manifest.is_git_repo);
    assert_eq!(
        snap.manifest.source_commit.as_deref(),
        Some(detached_oid.as_str())
    );
    let keep_ref = snap.manifest.git_keep_ref.as_deref().unwrap();
    assert!(keep_ref.starts_with("refs/yugfs/snapshots/"));
    // 验证主仓存在保活引用。
    assert_eq!(test_git(&repo, &["rev-parse", keep_ref]), detached_oid);

    // 切回 main 分支，使 detached_oid 仅靠 keep_ref 可达。
    test_git(&repo, &["checkout", "main"]);

    // 恢复 Snapshot 为新 Git Worktree。
    let restored = area.path().join("restored-wt");
    let res = restore_snapshot_with_layout(
        &engine,
        &SnapshotRestoreOptions {
            target: "git-v1".into(),
            path: Some(restored.clone()),
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        None,
        false,
    )
    .unwrap();
    assert!(res.is_git_repo);
    assert_eq!(test_git(&restored, &["rev-parse", "HEAD"]), detached_oid);
    assert_eq!(
        fs::read(restored.join("tracked.txt")).unwrap(),
        b"detached-commit"
    );
    assert_eq!(
        fs::read(restored.join("untracked.txt")).unwrap(),
        b"local-extra"
    );
    // 验证 Git Index 已正确加载 HEAD 并刷新：tracked.txt 为干净状态，仅 untracked.txt 为未跟踪。
    let status = test_git(&restored, &["status", "--porcelain"]);
    assert_eq!(status, "?? untracked.txt");

    // 清理恢复的 worktree，再删除 Snapshot，验证 git_keep_ref 同步清理。
    test_git(
        &repo,
        &["worktree", "remove", "--force", restored.to_str().unwrap()],
    );
    let removed = remove_snapshot_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        &SnapshotRemoveOptions {
            repo: repo.clone(),
            target: "git-v1".into(),
            all: true,
            dry_run: false,
            cancel: CancelToken::default(),
        },
    )
    .unwrap();
    assert!(removed.git_ref_removed);
    let check_ref = Command::new("git")
        .current_dir(&repo)
        .args(["rev-parse", "--verify", "--quiet", keep_ref])
        .status()
        .unwrap();
    assert!(!check_ref.success());
}

#[test]
fn snapshot_rwlock_prune_keep_and_idempotent_recover() {
    let area = TempArea::new("lock-prune-recover");
    let mgmt = area.mgmt();
    let src = area.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("f.txt"), b"payload").unwrap();

    let engine = Engine::new();
    let s1 = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src.clone(),
            name: Some("s1".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(15));
    let s2 = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src.clone(),
            name: Some("s2".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();

    // 1. 持有共享读锁时，删除必须报 SNAPSHOT_IN_USE。
    let rec_dir = Chain::open(&mgmt.root.join(SNAPSHOT_RECORDS_DIR)).unwrap();
    let read_lock = ImmutableLock::try_shared(rec_dir.last(), &s1.manifest.snapshot_id)
        .unwrap()
        .unwrap();
    let busy_err = remove_snapshot_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        &SnapshotRemoveOptions {
            repo: src.clone(),
            target: "s1".into(),
            all: true,
            dry_run: false,
            cancel: CancelToken::default(),
        },
    )
    .unwrap_err();
    assert_eq!(busy_err.code, "SNAPSHOT_IN_USE");
    drop(read_lock);

    // 2. prune --keep 1 保留最新 s2，清理旧 s1。
    let pruned = prune_snapshots_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        Some(mgmt.clone()),
        &SnapshotPruneOptions {
            repo: src.clone(),
            all: true,
            keep: Some(1),
            dry_run: false,
            cancel: CancelToken::default(),
        },
    )
    .unwrap();
    assert_eq!(pruned.removed, 1);
    assert!(!s1.manifest.path.exists());
    assert!(s2.manifest.path.exists());

    // 3. 模拟中断残留（Creating 状态）与孤立临时目录（.yugfs-<operation_id>），验证 recover 清理与幂等重入。
    let orphan_dir = mgmt
        .root
        .join(SNAPSHOT_DATA_BUCKET)
        .join(&s2.manifest.project)
        .join(format!(".yugfs-{}", operation_id()));
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::write(orphan_dir.join("junk.txt"), b"junk").unwrap();

    let broken_snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src.clone(),
            name: Some("broken".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();
    let fname = snapshot_record_file(&broken_snap.manifest.snapshot_id).unwrap();
    let mut rec = read_snapshot_manifest(rec_dir.last(), &fname).unwrap();
    rec.state = RecordState::Creating;
    save_snapshot_manifest(rec_dir.last(), &rec, true).unwrap();

    let rec1 = recover_snapshots_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        Some(mgmt.clone()),
        &SnapshotRecoverOptions {
            repo: src.clone(),
            target: None,
            all: true,
            dry_run: false,
            cancel: CancelToken::default(),
        },
    )
    .unwrap();
    assert_eq!(rec1.recovered, 2);
    assert!(!orphan_dir.exists());
    assert!(!broken_snap.manifest.path.exists());
    // 正常的 s2 必须毫发无损。
    assert!(s2.manifest.path.exists());

    // 幂等重复执行 recover：0 恢复、0 失败。
    let rec2 = recover_snapshots_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        Some(mgmt.clone()),
        &SnapshotRecoverOptions {
            repo: src,
            target: None,
            all: true,
            dry_run: false,
            cancel: CancelToken::default(),
        },
    )
    .unwrap();
    assert_eq!(rec2.recovered, 0);
    assert_eq!(rec2.failed, 0);
}

#[test]
fn snapshot_preserves_internal_hardlinks_with_write_isolation_and_verifies_digest() {
    use crate::storage::platform::id;

    let area = TempArea::new("hardlinks");
    let mgmt = area.mgmt();
    let src = area.path().join("hl-src");
    fs::create_dir_all(&src).unwrap();
    let payload = vec![0x5Au8; 16 * 1024];
    fs::write(src.join("a.bin"), &payload).unwrap();
    fs::hard_link(src.join("a.bin"), src.join("b.bin")).unwrap();

    let src_id_a = id(Chain::open(&src.join("a.bin")).unwrap().last()).unwrap();
    let src_id_b = id(Chain::open(&src.join("b.bin")).unwrap().last()).unwrap();
    assert_eq!(src_id_a, src_id_b);

    let engine = Engine::new();
    let snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src.clone(),
            name: Some("hl-v1".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();
    assert_eq!(
        snap.manifest.file_semantics.hardlink_policy,
        "preserve-internal"
    );

    // 校验含内部闭合硬链接的 Snapshot 树 SHA-256 通过。
    let info = snapshot_info_in_root(
        &mgmt.root,
        &mgmt.volume,
        None,
        "hl-v1",
        true,
        VerifyMode::FullSha256,
    )
    .unwrap();
    assert_eq!(info.status, SnapshotStatus::Ready);
    assert_eq!(info.integrity_verified, Some(true));

    // 快照内 a.bin 与 b.bin 保持内部硬链接语义，且与源文件隔离（不同 File ID）。
    let snap_a = snap.manifest.path.join("tree").join("a.bin");
    let snap_b = snap.manifest.path.join("tree").join("b.bin");
    let snap_id_a = id(Chain::open(&snap_a).unwrap().last()).unwrap();
    let snap_id_b = id(Chain::open(&snap_b).unwrap().last()).unwrap();
    assert_eq!(snap_id_a, snap_id_b);
    assert_ne!(snap_id_a, src_id_a);

    // 恢复到目标目录后，修改目标 a.bin 不影响源与 Snapshot。
    let restored = area.path().join("hl-restored");
    restore_snapshot_with_layout(
        &engine,
        &SnapshotRestoreOptions {
            target: "hl-v1".into(),
            path: Some(restored.clone()),
            allow_copy: true,
            ..Default::default()
        },
        mgmt,
        None,
        false,
    )
    .unwrap();
    fs::write(restored.join("a.bin"), b"changed").unwrap();
    assert_eq!(fs::read(src.join("a.bin")).unwrap(), payload);
    assert_eq!(fs::read(&snap_a).unwrap(), payload);
}

#[test]
fn snapshot_tracked_only_scope_and_conflicted_index_rejection() {
    let area = TempArea::new("git-scope");
    let mgmt = area.mgmt();
    let repo = area.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    test_git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("tracked.txt"), b"base").unwrap();
    test_git(&repo, &["add", "."]);
    test_git(&repo, &["commit", "-m", "base"]);
    fs::write(repo.join("untracked.txt"), b"extra").unwrap();

    let engine = Engine::new();
    let snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: repo.clone(),
            name: Some("tracked-only".into()),
            scope: SnapshotCaptureScope::TrackedOnly,
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();
    assert!(snap.manifest.path.join("tree").join("tracked.txt").exists());
    assert!(
        !snap
            .manifest
            .path
            .join("tree")
            .join("untracked.txt")
            .exists()
    );

    // 制造合并冲突，验证 Snapshot 创建明确拒绝（CONFLICTED_INDEX）。
    test_git(&repo, &["checkout", "-b", "side"]);
    fs::write(repo.join("tracked.txt"), b"side-change").unwrap();
    test_git(&repo, &["commit", "-am", "side"]);
    test_git(&repo, &["checkout", "main"]);
    fs::write(repo.join("tracked.txt"), b"main-change").unwrap();
    test_git(&repo, &["commit", "-am", "main"]);
    let merge_out = Command::new("git")
        .current_dir(&repo)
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
            "merge",
            "side",
        ])
        .output()
        .unwrap();
    assert!(
        !merge_out.status.success(),
        "expected merge conflict, stdout={}, stderr={}",
        String::from_utf8_lossy(&merge_out.stdout),
        String::from_utf8_lossy(&merge_out.stderr)
    );
    let conflict_status = test_git(&repo, &["status", "--porcelain"]);
    assert!(
        conflict_status.contains("UU tracked.txt"),
        "merge did not produce expected conflicted index: {conflict_status:?}"
    );

    let err = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: repo,
            name: Some("conflict".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "CONFLICTED_INDEX");
}

#[test]
fn snapshot_rejects_silent_copy_on_non_refs_large_file_without_allow_copy() {
    let area = TempArea::new("no-silent-copy");
    let mgmt = area.mgmt();
    // 仅在非 ReFS 卷（如 NTFS TEMP）上验证无 --allow-copy 时拒绝静默物理复制大文件。
    let cap = capabilities(Chain::open(area.path()).unwrap().last()).unwrap();
    if cap.block_refcounting {
        return;
    }
    let src = area.path().join("big-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("big.bin"), vec![0xABu8; 64 * 1024]).unwrap();

    let engine = Engine::new();
    let err = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src,
            name: Some("no-copy".into()),
            source_stable: true,
            allow_copy: false,
            ..Default::default()
        },
        mgmt,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "CLONE_UNSUPPORTED");
}

#[test]
fn snapshot_preserves_cross_directory_internal_hardlinks_across_create_and_restore() {
    use crate::storage::platform::id;

    let area = TempArea::new("cross-dir-hl");
    let mgmt = area.mgmt();
    let src = area.path().join("src");
    fs::create_dir_all(src.join("dir_a")).unwrap();
    fs::create_dir_all(src.join("dir_b")).unwrap();
    let payload = vec![0x3Cu8; 16 * 1024];
    fs::write(src.join("dir_a").join("x.bin"), &payload).unwrap();
    // 跨顶层目录硬链接 + 顶层与子目录硬链接
    fs::hard_link(
        src.join("dir_a").join("x.bin"),
        src.join("dir_b").join("y.bin"),
    )
    .unwrap();
    fs::hard_link(src.join("dir_a").join("x.bin"), src.join("top.bin")).unwrap();

    let src_id = id(Chain::open(&src.join("dir_a").join("x.bin"))
        .unwrap()
        .last())
    .unwrap();

    let engine = Engine::new();
    let snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src.clone(),
            name: Some("xdir".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();

    let restored = area.path().join("restored-xdir");
    restore_snapshot_with_layout(
        &engine,
        &SnapshotRestoreOptions {
            target: "xdir".into(),
            path: Some(restored.clone()),
            allow_copy: true,
            ..Default::default()
        },
        mgmt,
        None,
        false,
    )
    .unwrap();

    let id_x = id(Chain::open(&restored.join("dir_a").join("x.bin"))
        .unwrap()
        .last())
    .unwrap();
    let id_y = id(Chain::open(&restored.join("dir_b").join("y.bin"))
        .unwrap()
        .last())
    .unwrap();
    let id_t = id(Chain::open(&restored.join("top.bin")).unwrap().last()).unwrap();
    assert_eq!(id_x, id_y);
    assert_eq!(id_x, id_t);
    assert_ne!(id_x, src_id);

    // 写入目标 dir_a/x.bin 在目标 dir_b/y.bin 与 top.bin 可见，但源与快照均隔离不受影响。
    fs::write(restored.join("dir_a").join("x.bin"), b"updated-via-x").unwrap();
    assert_eq!(
        fs::read(restored.join("dir_b").join("y.bin")).unwrap(),
        b"updated-via-x"
    );
    assert_eq!(
        fs::read(restored.join("top.bin")).unwrap(),
        b"updated-via-x"
    );
    assert_eq!(fs::read(src.join("dir_a").join("x.bin")).unwrap(), payload);
    assert_eq!(
        fs::read(snap.manifest.path.join("tree").join("dir_a").join("x.bin")).unwrap(),
        payload
    );
}

#[test]
fn snapshot_restore_checks_clone_support_before_registering_worktree() {
    let area = TempArea::new("restore-rollback");
    let mgmt = area.mgmt();
    let cap = capabilities(Chain::open(area.path()).unwrap().last()).unwrap();
    if cap.block_refcounting {
        return;
    }
    let repo = area.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    test_git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("big.bin"), vec![0x7Eu8; 64 * 1024]).unwrap();
    test_git(&repo, &["add", "."]);
    test_git(&repo, &["commit", "-m", "init"]);

    let engine = Engine::new();
    let _snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: repo.clone(),
            name: Some("rb-v1".into()),
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();

    // 在非 ReFS 卷上以 allow_copy=false 恢复含大文件的 Git Snapshot：
    // 必须在注册 Worktree 之前发现 CLONE_UNSUPPORTED，
    // 不得残留 Git Worktree 登记与目标目录。
    let restored = area.path().join("should-rollback-wt");
    let err = restore_snapshot_with_layout(
        &engine,
        &SnapshotRestoreOptions {
            target: "rb-v1".into(),
            path: Some(restored.clone()),
            allow_copy: false,
            ..Default::default()
        },
        mgmt,
        None,
        false,
    )
    .unwrap_err();
    assert_eq!(err.code, "CLONE_UNSUPPORTED");
    assert!(!restored.exists(), "失败回滚后半成品目录必须已清理");
    let wt_list = test_git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(
        !wt_list.contains("should-rollback-wt"),
        "失败回滚后主仓不得残留脏 worktree 登记：{wt_list}"
    );
}

#[test]
fn changed_keep_ref_survives_snapshot_cleanup() {
    use super::record::{pin_git_commit, unpin_git_commit};
    let area = TempArea::new("ref-cas");
    let repo = area.path().to_owned();
    test_git(&repo, &["init", "-b", "main"]);
    test_git(&repo, &["commit", "--allow-empty", "-m", "first"]);
    let expected = test_git(&repo, &["rev-parse", "HEAD"]);
    let key = operation_id();
    let reference = pin_git_commit(&repo, &key, expected.trim()).unwrap();
    assert!(pin_git_commit(&repo, &key, expected.trim()).is_err());
    test_git(&repo, &["commit", "--allow-empty", "-m", "second"]);
    test_git(&repo, &["update-ref", &reference, "HEAD"]);
    assert!(unpin_git_commit(Some(&repo), Some(&reference), &key, Some(expected.trim())).is_err());
    assert_eq!(
        test_git(&repo, &["rev-parse", &reference]),
        test_git(&repo, &["rev-parse", "HEAD"])
    );
}

#[test]
fn modification_after_verification_blocks_snapshot_publication() {
    let area = TempArea::new("verify-race");
    let mgmt = area.mgmt();
    let src = area.path().join("repo");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("file"), b"before").unwrap();
    let engine = Engine::new();
    let cancel = CancelToken::default();
    let snap = create_snapshot_with_layout(
        &engine,
        &SnapshotCreateOptions {
            source: src,
            source_stable: true,
            allow_copy: true,
            ..Default::default()
        },
        mgmt.clone(),
        false,
    )
    .unwrap();
    let locked = super::resolve::resolve_and_lock_snapshot(
        &mgmt,
        None,
        &snap.manifest.snapshot_id,
        VerifyMode::FullSha256,
        &cancel,
    )
    .unwrap();
    overwrite_same_size_preserve_timestamps_and_readonly(
        &snap.manifest.path.join("tree/file"),
        b"edited",
    );
    let dst = area.path().join("destination");
    fs::create_dir(&dst).unwrap();
    let id = crate::storage::platform::id(Chain::open(&dst).unwrap().last()).unwrap();
    let err =
        super::resolve::materialize_to_dir(&engine, &locked, &dst, &id, true, &cancel).unwrap_err();
    assert_eq!(err.code, "SOURCE_CHANGED");
    assert!(!dst.join("file").exists());
}
