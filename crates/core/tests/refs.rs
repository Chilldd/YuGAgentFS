//! 仅在显式指定且身份已核验的受管测试镜像内运行。不会创建或分离磁盘。
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use yugfs_core::*;
fn root() -> PathBuf {
    stats::suppress_unisolated_env_stats();
    let key = std::env::var("YUGFS_TEST_ID").expect("需指定已获授权的隔离镜像");
    let volume = volume::info(&key).unwrap();
    assert!(volume.managed && volume.mounted);
    let p = PathBuf::from(&volume.mounts[0]);
    assert_eq!(volume.mounts.len(), 1);
    assert_eq!(
        Engine::new().inspect_volume(&p).unwrap().volume,
        volume.volume_guid
    );
    p
}
fn hash(p: &Path) -> Vec<u8> {
    let mut file = File::open(p).unwrap();
    let mut h = Sha256::new();
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n])
    }
    h.finalize().to_vec()
}
#[test]
#[ignore = "需要明确授权的 ReFS 隔离镜像"]
fn refs_tree() {
    let t = tempfile::tempdir_in(root()).unwrap();
    let e = Engine::new();
    let s = t.path().join("项目");
    let a = t.path().join("甲");
    let b = t.path().join("乙");
    fs::create_dir(&s).unwrap();
    fs::create_dir(s.join("空")).unwrap();
    let c = e.inspect_volume(&s).unwrap().cluster_bytes as usize;
    assert_eq!(c, 4096);
    for n in [0, 1000, 8192, 10000] {
        fs::write(s.join(n.to_string()), vec![n as u8; n]).unwrap()
    }
    let plan = e.clone_path(&s, &a).plan().unwrap();
    assert_eq!(plan.planned.cloned_bytes, 16384);
    assert!(!a.exists());
    let err = e
        .clone_path(&s, &a)
        .mode(CloneMode::CloneOnly)
        .run()
        .unwrap_err();
    assert_eq!(err.data.unwrap()["blockers"].as_array().unwrap().len(), 2);
    let r = e.clone_path(&s, &a).run().unwrap();
    let v = r.actual;
    assert_eq!((v.empty, v.copied, v.cloned, v.mixed), (1, 1, 1, 1));
    assert_eq!(
        (v.cloned_bytes, v.written_bytes, v.logical_bytes),
        (16384, 2808, 19192)
    );
    assert!(a.join("空").is_dir());
    for n in [0, 1000, 8192, 10000] {
        assert_eq!(hash(&s.join(n.to_string())), hash(&a.join(n.to_string())))
    }
    for n in [1, c - 1, c, c + 1] {
        fs::write(s.join(n.to_string()), vec![17; n]).unwrap()
    }
    let token = CancelToken::default();
    std::thread::scope(|scope| {
        let j = scope.spawn(|| {
            e.clone_path(&s, t.path().join("cancel"))
                .cancel_token(token.clone())
                .on_progress(|p| {
                    if p.stage == "validate" {
                        token.cancel()
                    }
                })
                .run()
        });
        let r = e.clone_path(&s, &b).run().unwrap();
        assert!(r.plan.published);
        let err = j.join().unwrap().unwrap_err();
        assert_eq!(err.code, "CANCELLED");
        assert!(
            err.data.unwrap()["cleanup"]["errors"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    });
    assert_eq!(fs::read_dir(t.path()).unwrap().count(), 3);
    for n in [1, c - 1, c, c + 1] {
        assert_eq!(hash(&s.join(n.to_string())), hash(&b.join(n.to_string())))
    }
    let old = hash(&s.join("8192"));
    fs::rename(a.join("8192"), a.join("renamed")).unwrap();
    fs::write(a.join("renamed"), "short").unwrap();
    fs::remove_file(a.join("10000")).unwrap();
    assert_eq!(hash(&s.join("8192")), old);
    fs::remove_dir_all(&s).unwrap();
    assert_eq!(hash(&b.join("8192")), old);
    assert_eq!(fs::read(b.join("10000")).unwrap(), vec![16; 10000]);
    let out = t.path().join("only");
    e.clone_path(b.join("8192"), &out)
        .mode(CloneMode::CloneOnly)
        .run()
        .unwrap();
    assert_eq!(hash(&out), old);
}
#[test]
#[ignore = "真实分段和哈希验证，向已授权动态镜像写入约 1 GiB"]
fn refs_segments() {
    let t = tempfile::tempdir_in(root()).unwrap();
    let s = t.path().join("source");
    let mut f = File::create_new(&s).unwrap();
    let chunk = vec![111; 1 << 20];
    for _ in 0..1023 {
        f.write_all(&chunk).unwrap()
    }
    f.write_all(&chunk[..chunk.len() - 1]).unwrap();
    drop(f);
    for (idx, extra) in [0, 1, 4097].into_iter().enumerate() {
        File::options()
            .append(true)
            .open(&s)
            .unwrap()
            .write_all(&vec![17; extra])
            .unwrap();
        let d = t.path().join(idx.to_string());
        let r = Engine::new().clone_path(&s, &d).run().unwrap();
        let len = fs::metadata(&s).unwrap().len();
        assert_eq!(fs::metadata(&d).unwrap().len(), len);
        assert_eq!(r.actual.cloned_bytes, len - len % 4096);
        assert_eq!(hash(&s), hash(&d));
    }
}
#[test]
#[ignore = "需要明确授权的 ReFS 隔离镜像"]
fn refs_cross_volume() {
    let t = tempfile::tempdir_in(root()).unwrap();
    let ntfs = tempfile::tempdir().unwrap();
    let input = ntfs.path().join("input");
    fs::write(&input, vec![0x5a; 65536]).unwrap();
    let dst = t.path().join("copy");
    let e = Engine::new();
    assert!(!e.probe(&input, &dst).unwrap().same_volume);
    for mode in [CloneMode::Clone, CloneMode::CloneOnly] {
        assert_eq!(
            e.clone_path(&input, &dst)
                .mode(mode)
                .run()
                .unwrap_err()
                .code,
            "VOLUME_MISMATCH"
        );
        assert!(!dst.exists())
    }
    let r = e
        .clone_path(&input, &dst)
        .mode(CloneMode::Auto)
        .run()
        .unwrap();
    assert_eq!(r.plan.actual_mode, Some(CloneMode::Copy));
    assert_eq!(r.plan.warnings.len(), 1);
    assert_eq!(hash(&input), hash(&dst));
    let target = t.path().join("race");
    let arrivals = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let run = || {
            e.clone_path(&dst, &target)
                .mode(CloneMode::Auto)
                .on_progress(|p| {
                    if p.stage == "publish" {
                        use std::sync::atomic::Ordering;
                        arrivals.fetch_add(1, Ordering::SeqCst);
                        let start = std::time::Instant::now();
                        while arrivals.load(Ordering::SeqCst) < 2 && start.elapsed().as_secs() < 2 {
                            std::thread::yield_now();
                        }
                    }
                })
                .run()
        };
        let a = scope.spawn(run);
        let b = run();
        let a = a.join().unwrap();
        assert_eq!(
            arrivals.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "{a:?} {b:?}"
        );
        assert_ne!(a.is_ok(), b.is_ok(), "{a:?} {b:?}");
    });
    assert_eq!(t.path().read_dir().unwrap().count(), 2);
    assert_eq!(hash(&input), hash(&target));
}
#[test]
#[ignore = "仅在指定测试镜像中探测操作期间是否允许独占锁卷，不卸载"]
fn busy_volume_and_pinned_parent() {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use std::sync::Mutex;
    use windows::Win32::{
        Foundation::HANDLE,
        System::{IO::DeviceIoControl, Ioctl::FSCTL_LOCK_VOLUME},
    };
    let vol = volume::info(&std::env::var("YUGFS_TEST_ID").unwrap()).unwrap();
    let t = tempfile::tempdir_in(root()).unwrap();
    let src = t.path().join("src");
    fs::write(&src, vec![42; 65536]).unwrap();
    let parent = t.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let dst = parent.join("out");
    let phases = Mutex::new(vec![]);
    let token = CancelToken::default();
    let err = Engine::new()
        .clone_path(&src, &dst)
        .cancel_token(token.clone())
        .on_progress(|p| {
            if !matches!(p.stage, "plan" | "transfer" | "validate" | "publish") {
                return;
            }
            assert!(fs::rename(&parent, t.path().join("replaced")).is_err());
            let f = File::options()
                .read(true)
                .write(true)
                .share_mode(3)
                .open(vol.volume_guid.trim_end_matches('\\'))
                .unwrap();
            let err = unsafe {
                DeviceIoControl(
                    HANDLE(f.as_raw_handle()),
                    FSCTL_LOCK_VOLUME,
                    None,
                    0,
                    None,
                    0,
                    Some(&mut 0),
                    None,
                )
            }
            .unwrap_err();
            assert_eq!(err.code().0 as u32, 0x80070005);
            phases.lock().unwrap().push(p.stage);
            if p.stage == "publish" {
                token.cancel()
            }
        })
        .run()
        .unwrap_err();
    assert_eq!(err.code, "CANCELLED", "{err:?}");
    assert_eq!(
        phases.into_inner().unwrap(),
        ["plan", "transfer", "transfer", "validate", "publish"]
    );
    assert_eq!(fs::read_dir(parent).unwrap().count(), 0);
}

#[test]
#[ignore = "需要明确授权的 ReFS 隔离镜像"]
fn refs_sparse_files() {
    use std::io::{Seek, SeekFrom};
    use std::os::windows::{fs::MetadataExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE,
        System::{
            IO::DeviceIoControl,
            Ioctl::{FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_SET_SPARSE},
        },
    };

    fn make_sparse(path: &Path, len: u64, writes: &[(u64, &[u8])]) {
        let mut f = File::create_new(path).unwrap();
        let enable: u8 = 1;
        unsafe {
            DeviceIoControl(
                HANDLE(f.as_raw_handle()),
                FSCTL_SET_SPARSE,
                Some((&enable as *const u8).cast()),
                1,
                None,
                0,
                Some(&mut 0),
                None,
            )
            .unwrap();
        }
        f.set_len(len).unwrap();
        for (off, data) in writes {
            f.seek(SeekFrom::Start(*off)).unwrap();
            f.write_all(data).unwrap();
        }
        f.sync_all().unwrap();
    }

    fn allocated_ranges(path: &Path) -> Vec<(u64, u64)> {
        let f = File::open(path).unwrap();
        let len = f.metadata().unwrap().len();
        if len == 0 {
            return vec![];
        }
        let query = FILE_ALLOCATED_RANGE_BUFFER {
            FileOffset: 0,
            Length: len as i64,
        };
        let mut out = vec![FILE_ALLOCATED_RANGE_BUFFER::default(); 64];
        let mut returned = 0u32;
        unsafe {
            DeviceIoControl(
                HANDLE(f.as_raw_handle()),
                FSCTL_QUERY_ALLOCATED_RANGES,
                Some((&query as *const FILE_ALLOCATED_RANGE_BUFFER).cast()),
                size_of::<FILE_ALLOCATED_RANGE_BUFFER>() as u32,
                Some(out.as_mut_ptr().cast()),
                (out.len() * size_of::<FILE_ALLOCATED_RANGE_BUFFER>()) as u32,
                Some(&mut returned),
                None,
            )
            .unwrap();
        }
        let count = returned as usize / size_of::<FILE_ALLOCATED_RANGE_BUFFER>();
        out[..count]
            .iter()
            .map(|r| (r.FileOffset as u64, r.Length as u64))
            .collect()
    }

    let t = tempfile::tempdir_in(root()).unwrap();
    let src = t.path().join("sparse-src");
    let dst = t.path().join("sparse-dst");
    fs::create_dir(&src).unwrap();

    // 1) 0 字节稀疏文件
    make_sparse(&src.join("empty.bin"), 0, &[]);
    // 2) 对齐多空洞稀疏文件（前洞 + 中段数据 + 后洞 + 末尾对齐数据）
    let block_a = vec![0x3Au8; 8192];
    let block_b = vec![0x7Cu8; 4096];
    make_sparse(
        &src.join("aligned.bin"),
        256 * 1024,
        &[(64 * 1024, &block_a), (192 * 1024, &block_b)],
    );
    // 3) 非对齐尾部有数据的稀疏文件
    let tail_data = vec![0xA5u8; 777];
    make_sparse(
        &src.join("unaligned-data.bin"),
        128 * 1024 + 777,
        &[(32 * 1024, &block_b), (128 * 1024, &tail_data)],
    );
    // 4) 非对齐尾部为空洞的稀疏文件
    make_sparse(
        &src.join("unaligned-hole.bin"),
        128 * 1024 + 513,
        &[(16 * 1024, &block_b)],
    );

    let report = Engine::new().clone_path(&src, &dst).run().unwrap();
    assert!(report.plan.published);
    assert_eq!(report.plan.actual_mode, Some(CloneMode::Clone));
    assert!(report.actual.cloned_bytes > 0);
    assert_eq!(
        report.actual.logical_bytes,
        report.actual.cloned_bytes + report.actual.written_bytes + report.actual.sparse_hole_bytes
    );
    assert!(report.actual.sparse_hole_bytes > 0);

    for name in [
        "empty.bin",
        "aligned.bin",
        "unaligned-data.bin",
        "unaligned-hole.bin",
    ] {
        let s = src.join(name);
        let d = dst.join(name);
        let dm = fs::metadata(&d).unwrap();
        assert_eq!(dm.len(), fs::metadata(&s).unwrap().len(), "{name}");
        assert_ne!(
            dm.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE.0,
            0,
            "{name} 必须保留稀疏属性"
        );
        assert_eq!(hash(&s), hash(&d), "{name} SHA-256 必须一致");
        if name != "empty.bin" {
            let dr = allocated_ranges(&d);
            let total_alloc: u64 = dr.iter().map(|(_, l)| *l).sum();
            assert!(
                total_alloc < dm.len(),
                "{name} 稀疏空洞未保留: alloc={total_alloc}, len={}",
                dm.len()
            );
        }
    }

    // 删除源后副本内容仍完整独立
    let expected_aligned = hash(&dst.join("aligned.bin"));
    let expected_unaligned = hash(&dst.join("unaligned-data.bin"));
    fs::remove_dir_all(&src).unwrap();
    assert_eq!(hash(&dst.join("aligned.bin")), expected_aligned);
    assert_eq!(hash(&dst.join("unaligned-data.bin")), expected_unaligned);
}

#[test]
#[ignore = "需要明确授权的 ReFS 隔离镜像"]
fn refs_cow_deep_stats_and_hardlinks() {
    let t = tempfile::tempdir_in(root()).unwrap();
    let e = Engine::new();

    // 1. 纯小文件目录 + allow_small_file_copy 在 Clone 模式下不应报 CLONE_UNSUPPORTED
    let small_src = t.path().join("small-src");
    let small_dst = t.path().join("small-dst");
    fs::create_dir(&small_src).unwrap();
    for i in 0..8 {
        fs::write(small_src.join(format!("f{i}.txt")), b"tiny").unwrap();
    }
    let small_rep = e
        .clone_path(&small_src, &small_dst)
        .mode(CloneMode::Clone)
        .allow_small_file_copy()
        .run()
        .unwrap();
    assert!(small_rep.plan.published);
    assert_eq!(small_rep.actual.copied, 8);
    assert_eq!(small_rep.actual.cloned_bytes, 0);

    // 2. 闭合内部硬链接 + 大文件 COW + 深度物理簇探针
    let src = t.path().join("hl-src");
    let dst = t.path().join("hl-dst");
    fs::create_dir_all(src.join("sub")).unwrap();
    let mut big = File::create_new(src.join("big.bin")).unwrap();
    big.write_all(&vec![0x5Au8; 1 << 20]).unwrap();
    big.sync_all().unwrap();
    drop(big);
    fs::hard_link(src.join("big.bin"), src.join("sub/big-alias.bin")).unwrap();

    let rep = e
        .clone_path(&src, &dst)
        .mode(CloneMode::Clone)
        .allow_small_file_copy()
        .hardlink_policy(HardlinkPolicy::PreserveInternal)
        .run()
        .unwrap();
    assert!(rep.plan.published);
    assert_eq!(rep.actual.cloned, 1);
    assert_eq!(rep.actual.hardlinked, 1);
    assert_eq!(rep.actual.cloned_bytes, 1 << 20);

    // 刷盘后深度物理簇探针：源与目标应真实共享物理簇，且去重硬链接
    let probe_before = stats::probe_deep_clusters_multi(
        &[src.as_path(), dst.as_path()],
        &stats::DeepProbeOptions {
            measurement_scope: "refs-cow-test-before".into(),
            cloned_bytes_reported: Some(rep.actual.cloned_bytes),
            cancel: CancelToken::default(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(probe_before.hardlink_deduped_files, 2);
    assert!(
        probe_before.shared_physical_cluster_bytes >= (1 << 20),
        "COW 后源与目标应共享 1 MiB 物理簇: {probe_before:?}"
    );

    // 目标内修改其中一个别名，另一个别名可见且源文件不受影响，同时共享物理簇下降
    let mut mut_f = File::create(dst.join("sub/big-alias.bin")).unwrap();
    mut_f.write_all(&vec![0xA5u8; 1 << 20]).unwrap();
    mut_f.sync_all().unwrap();
    drop(mut_f);
    assert_eq!(
        hash(&dst.join("big.bin")),
        hash(&dst.join("sub/big-alias.bin"))
    );
    assert_ne!(hash(&dst.join("big.bin")), hash(&src.join("big.bin")));

    let probe_after = stats::probe_deep_clusters_multi(
        &[src.as_path(), dst.as_path()],
        &stats::DeepProbeOptions {
            measurement_scope: "refs-cow-test-after".into(),
            cloned_bytes_reported: Some(rep.actual.cloned_bytes),
            cancel: CancelToken::default(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        probe_after.shared_physical_cluster_bytes, 0,
        "完整覆盖目标后源与目标不再共享物理簇: {probe_after:?}"
    );
}

#[test]
#[ignore = "需要明确授权的 ReFS 隔离镜像"]
fn refs_peer_cluster_completeness_and_external_apply_cow_regression() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Command;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .env_clear()
            .envs(
                std::env::vars_os()
                    .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
            )
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=ReFSFixture",
                "-c",
                "user.email=refs@localhost",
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
    }

    let t = tempfile::tempdir_in(root()).unwrap();
    let main = t.path().join("main");
    let ext_wt = t.path().join("ext-wt");
    fs::create_dir_all(main.join("out")).unwrap();
    run_git(&main, &["init", "-b", "main"]);
    fs::write(main.join(".gitignore"), "out/\n").unwrap();
    fs::write(main.join("README.md"), "refs-test\n").unwrap();
    run_git(&main, &["add", "."]);
    run_git(&main, &["commit", "-m", "init"]);
    run_git(
        &main,
        &[
            "worktree",
            "add",
            "-b",
            "refs/ext",
            "--",
            ext_wt.to_str().unwrap(),
            "HEAD",
        ],
    );

    // 1. 在主仓创建 1 MiB 忽略文件，并以严格 ReFS COW（allow_copy = false）执行 External Apply
    let mut shared_src = File::create_new(main.join("out/shared.bin")).unwrap();
    shared_src.write_all(&vec![0x5Au8; 1 << 20]).unwrap();
    shared_src.sync_all().unwrap();
    drop(shared_src);

    // 目标工作树预置用户独占文件 256 KiB
    fs::create_dir_all(ext_wt.join("out")).unwrap();
    let mut excl_f = File::create_new(ext_wt.join("out/exclusive.bin")).unwrap();
    excl_f.write_all(&vec![0x3Cu8; 256 * 1024]).unwrap();
    excl_f.sync_all().unwrap();
    drop(excl_f);

    let engine = Engine::new();
    let apply_rep = engine
        .apply_state_to_worktree(&workspace::ExternalApplyOptions {
            worktree: ext_wt.clone(),
            source: Some(main.clone()),
            inherit_ignored: workspace::InheritIgnoredPolicy::SafeDefault,
            allow_copy: false,
            ..Default::default()
        })
        .unwrap();
    assert!(apply_rep.clone_supported);
    assert_eq!(apply_rep.clone_verified, Some(true));
    assert!(apply_rep.cloned_bytes >= (1 << 20));
    assert_eq!(
        hash(&main.join("out/shared.bin")),
        hash(&ext_wt.join("out/shared.bin"))
    );
    assert_eq!(
        fs::metadata(ext_wt.join("out/exclusive.bin"))
            .unwrap()
            .len(),
        256 * 1024
    );

    // 2. 真实 ReFS 对照物理簇测量：完整测量下 shared >= 1 MiB 且 exclusive >= 256 KiB
    let stats_ok =
        workspace::inspect_external_worktree_stats(&ext_wt, true, CancelToken::default()).unwrap();
    assert!(stats_ok.clone_supported);
    assert_eq!(stats_ok.peer_count, 1);
    let deep_ok = stats_ok.deep.expect("expected deep stats");
    assert!(deep_ok.measurement_complete, "deep_ok={deep_ok:?}");
    assert_eq!(deep_ok.target_measurement_complete, Some(true));
    assert_eq!(deep_ok.peer_measurement_complete, Some(true));
    assert_eq!(deep_ok.failed_count, 0);
    assert!(
        deep_ok.shared_with_peers_bytes.unwrap() >= (1 << 20),
        "ReFS COW 后应实测到至少 1 MiB 共享物理簇: {deep_ok:?}"
    );
    assert!(
        deep_ok.exclusive_physical_cluster_bytes.unwrap() >= (256 * 1024),
        "目标独占文件应实测到至少 256 KiB 独占物理簇: {deep_ok:?}"
    );
    assert!(
        deep_ok
            .caveats
            .iter()
            .any(|c| c.contains("不得直接视为删除后必然释放的磁盘空间"))
    );

    // 3. 独占锁住主仓共享文件模拟对照工作树读取失败 -> 必须判定不完整并提示共享可能低估/独占可能高估
    let _lock_peer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(main.join("out/shared.bin"))
        .unwrap();
    let stats_partial =
        workspace::inspect_external_worktree_stats(&ext_wt, true, CancelToken::default()).unwrap();
    let deep_partial = stats_partial.deep.expect("expected deep stats");
    assert!(
        !deep_partial.measurement_complete,
        "deep_partial={deep_partial:?}"
    );
    assert_eq!(deep_partial.target_measurement_complete, Some(true));
    assert_eq!(deep_partial.peer_measurement_complete, Some(false));
    assert!(deep_partial.peer_failed_count.unwrap() >= 1);
    assert!(deep_partial.failed_count >= 1);
    assert!(
        deep_partial
            .caveats
            .iter()
            .any(|c| c.contains("可能被低估") && c.contains("可能被高估"))
    );
}
