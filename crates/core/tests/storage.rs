use std::fs;
use yugfs_core::*;

fn test_engine() -> Engine {
    stats::suppress_unisolated_env_stats();
    Engine::new()
}
#[test]
fn preview_is_read_only() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("源");
    let d = t.path().join("目标");
    fs::create_dir(&s).unwrap();
    fs::write(s.join("1"), [0; 1000]).unwrap();
    let e = test_engine();
    let plan = e.clone_path(&s, &d).mode(CloneMode::Auto).plan().unwrap();
    assert_eq!(plan.actual_mode, Some(CloneMode::Copy));
    assert_eq!(plan.planned.written_bytes, 1000);
    assert!(!d.exists());
    assert_eq!(e.clone_path(&s, &d).plan().unwrap_err().exit_code(), 4);
    for bad in [
        "NUL.txt",
        "COM¹",
        "a:stream",
        "x.",
        "x ",
        "../escape",
        r"\\server\share\x",
    ] {
        assert_eq!(
            e.clone_path(&s, t.path().join(bad))
                .plan()
                .unwrap_err()
                .exit_code(),
            5,
            "{bad}"
        )
    }
    for p in [
        s.join("nested"),
        s.clone(),
        t.path().join("源/1"),
        t.path().into(),
    ] {
        assert_eq!(e.clone_path(&s, p).plan().unwrap_err().exit_code(), 5)
    }
    fs::create_dir(&d).unwrap();
    assert_eq!(e.clone_path(&s, &d).plan().unwrap_err().exit_code(), 3);
}
#[test]
fn special_files() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("source");
    let d = t.path().join("dest");
    let e = test_engine();
    fs::write(&s, "source").unwrap();
    fs::hard_link(&s, t.path().join("alias")).unwrap();
    assert_eq!(
        e.clone_path(&s, &d)
            .mode(CloneMode::Copy)
            .plan()
            .unwrap_err()
            .code,
        "UNSUPPORTED_FILE"
    );
    fs::remove_file(t.path().join("alias")).unwrap();
    fs::write(t.path().join("source:other"), "stream").unwrap();
    assert_eq!(
        e.clone_path(&s, &d)
            .mode(CloneMode::Copy)
            .plan()
            .unwrap_err()
            .code,
        "UNSUPPORTED_FILE"
    );
    assert!(!d.exists());
}
#[test]
fn cancellation_and_race() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("src");
    let d = t.path().join("dst");
    fs::create_dir(&s).unwrap();
    for i in 0..16 {
        fs::write(s.join(i.to_string()), [42; 4097]).unwrap()
    }
    stats::suppress_unisolated_env_stats();
    let e = Engine::builder().threads(2).build().unwrap();
    for phase in ["transfer", "validate", "publish", "completed"] {
        let token = CancelToken::default();
        let result = e
            .clone_path(&s, &d)
            .mode(CloneMode::Copy)
            .cancel_token(token.clone())
            .on_progress(|p| {
                if p.stage == phase && p.files > 0 {
                    token.cancel()
                }
            })
            .run();
        if phase == "completed" {
            assert!(result.unwrap().plan.published);
            break;
        }
        let err = result.unwrap_err();
        assert_eq!(err.code, "CANCELLED");
        assert!(
            err.data.as_ref().unwrap()["cleanup"]["residual"].is_null(),
            "{err:?}"
        );
        assert_eq!(t.path().read_dir().unwrap().count(), 1)
    }
    assert_eq!(fs::read(d.join("3")).unwrap(), [42; 4097]);
    let dst = t.path().join("race");
    let arrivals = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        let run = || {
            e.clone_path(&s, &dst)
                .mode(CloneMode::Copy)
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
    assert_eq!(t.path().read_dir().unwrap().count(), 3);
}
#[test]
fn parent_lock_and_foreign_object() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("src");
    let parent = t.path().join("parent");
    let dst = parent.join("dst");
    fs::create_dir(&s).unwrap();
    fs::create_dir(&parent).unwrap();
    fs::write(s.join("a"), "value").unwrap();
    let e = test_engine();
    let token = CancelToken::default();
    let err = e
        .clone_path(&s, &dst)
        .mode(CloneMode::Copy)
        .cancel_token(token.clone())
        .on_progress(|p| {
            if matches!(p.stage, "plan" | "transfer" | "validate" | "publish") {
                assert!(fs::rename(&parent, t.path().join("old")).is_err())
            }
            if p.stage == "publish" {
                let tmp = parent.read_dir().unwrap().next().unwrap().unwrap().path();
                fs::write(tmp.join("foreign"), "sentinel").unwrap();
                token.cancel()
            }
        })
        .run()
        .unwrap_err();
    assert_eq!(err.code, "CANCELLED", "{err:?}");
    let data = err.data.unwrap();
    let residual = std::path::Path::new(data["cleanup"]["residual"].as_str().unwrap());
    assert_eq!(fs::read(residual.join("foreign")).unwrap(), b"sentinel");
    assert!(!dst.exists());
}
#[test]
fn long_path_and_links() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("中文");
    let dst = t.path().join("新");
    let long = std::path::PathBuf::from("目录".repeat(80)).join("目录".repeat(80));
    fs::create_dir_all(src.join(&long)).unwrap();
    fs::write(src.join(&long).join("a"), "raw").unwrap();
    let e = test_engine();
    e.clone_path(&src, &dst)
        .mode(CloneMode::Copy)
        .run()
        .unwrap();
    assert_eq!(fs::read(dst.join(long).join("a")).unwrap(), b"raw");
    let link = t.path().join("link");
    if std::os::windows::fs::symlink_dir(t.path().join("missing"), &link).is_ok() {
        assert!(
            e.clone_path(&src, &link)
                .mode(CloneMode::Copy)
                .run()
                .is_err()
        );
        assert!(
            e.clone_path(&link, &src)
                .mode(CloneMode::Copy)
                .run()
                .is_err()
        );
        fs::remove_dir(link).unwrap()
    }
}
#[test]
fn kill_boundary() {
    use std::{
        process::Command,
        thread,
        time::{Duration, Instant},
    };
    if let Ok(phase) = std::env::var("YUGFS_KILL_FIXTURE") {
        let e = test_engine();
        e.clone_path("src", "out")
            .mode(CloneMode::Copy)
            .on_progress(|p| {
                if p.stage == phase {
                    std::fs::File::create_new("hit").unwrap();
                    loop {
                        thread::park()
                    }
                }
            })
            .run()
            .unwrap();
        panic!("未触发发布边界")
    }
    for phase in ["publish", "completed"] {
        for dir in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let root = t.path();
            let s = root.join("src");
            let d = root.join("out");
            if dir {
                fs::create_dir(&s).unwrap();
                fs::write(s.join("a"), "seed").unwrap()
            } else {
                fs::write(&s, "seed").unwrap()
            }
            let mut child = Command::new(std::env::current_exe().unwrap())
                .current_dir(root)
                .args(["--exact", "kill_boundary"])
                .env("YUGFS_KILL_FIXTURE", phase)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let start = Instant::now();
            while !root.join("hit").exists()
                && start.elapsed() < Duration::from_secs(10)
                && child.try_wait().unwrap().is_none()
            {
                thread::sleep(Duration::from_millis(10))
            }
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(root.join("hit").exists());
            let run = test_engine().clone_path(&s, &d).mode(CloneMode::Copy).run();
            if phase == "publish" {
                run.unwrap();
                assert_eq!(
                    root.read_dir()
                        .unwrap()
                        .filter(|entry| entry
                            .as_ref()
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".yugfs-"))
                        .count(),
                    1
                );
            } else {
                assert_eq!(run.unwrap_err().code, "TARGET_EXISTS")
            }
            assert_eq!(
                fs::read(if dir { d.join("a") } else { d }).unwrap(),
                b"seed"
            )
        }
    }
}
#[test]
fn foreign_item_blocks_publish_and_source_changes_abort() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("src");
    let d = t.path().join("dst");
    fs::create_dir(&s).unwrap();
    fs::write(s.join("a"), "value").unwrap();
    let e = test_engine();
    let err = e
        .clone_path(&s, &d)
        .mode(CloneMode::Copy)
        .on_progress(|p| {
            if p.stage == "publish" {
                fs::write(s.join("a"), "modified").unwrap()
            }
        })
        .run()
        .unwrap_err();
    assert_eq!(err.code, "SOURCE_CHANGED");
    assert!(!d.exists());
    let err = e
        .clone_path(&s, &d)
        .mode(CloneMode::Copy)
        .on_progress(|p| {
            if p.stage == "publish" {
                let stage = t
                    .path()
                    .read_dir()
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| p != &s)
                    .unwrap();
                fs::write(stage.join("unknown"), "foreign").unwrap()
            }
        })
        .run()
        .unwrap_err();
    assert_eq!(err.code, "PATH_UNSAFE");
    assert!(!d.exists());
    assert_eq!(
        fs::read(
            std::path::PathBuf::from(err.data.unwrap()["cleanup"]["residual"].as_str().unwrap())
                .join("unknown")
        )
        .unwrap(),
        b"foreign"
    );
}
#[test]
fn readonly_empty_and_worker_failure() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("src");
    let d = t.path().join("dst");
    fs::create_dir(&s).unwrap();
    let e = test_engine();
    let r = e.clone_path(&s, &d).run().unwrap();
    assert_eq!(r.workers, 0);
    assert_eq!(r.plan.actual_mode, None);
    let file = s.join("empty");
    fs::write(&file, []).unwrap();
    let mut attr = fs::metadata(&file).unwrap().permissions();
    attr.set_readonly(true);
    fs::set_permissions(&file, attr).unwrap();
    let err = e
        .clone_path(&s, d.join("fail"))
        .on_progress(|p| {
            if p.stage == "transfer" && p.files > 0 {
                panic!("模拟进度回调失败")
            }
        })
        .run()
        .unwrap_err();
    assert_eq!(err.code, "INTERNAL_ERROR");
    assert_eq!(d.read_dir().unwrap().count(), 0);
    let r = e.clone_path(&file, d.join("empty")).run().unwrap();
    assert_eq!(r.workers, 1);
    assert_eq!(r.actual.empty, 1);
    assert!(
        fs::metadata(d.join("empty"))
            .unwrap()
            .permissions()
            .readonly()
    )
}
#[test]
fn sparse_files_end_to_end() {
    use sha2::{Digest, Sha256};
    use std::{
        io::{Read, Seek, SeekFrom, Write},
        os::windows::{fs::MetadataExt, io::AsRawHandle},
    };
    use windows::Win32::{
        Foundation::{ERROR_MORE_DATA, HANDLE},
        Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE,
        System::{
            IO::DeviceIoControl,
            Ioctl::{FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_SET_SPARSE},
        },
    };

    let set_sparse = |f: &fs::File| unsafe {
        DeviceIoControl(
            HANDLE(f.as_raw_handle()),
            FSCTL_SET_SPARSE,
            None,
            0,
            None,
            0,
            Some(&mut 0),
            None,
        )
        .unwrap();
    };
    let allocated_ranges = |path: &std::path::Path| -> Vec<(u64, u64)> {
        let f = fs::File::open(path).unwrap();
        let len = f.metadata().unwrap().len();
        if len == 0 {
            return Vec::new();
        }
        let mut out = vec![FILE_ALLOCATED_RANGE_BUFFER::default(); 64];
        let mut ranges = Vec::new();
        let mut start = 0u64;
        while start < len {
            let q = FILE_ALLOCATED_RANGE_BUFFER {
                FileOffset: start as i64,
                Length: (len - start) as i64,
            };
            let mut returned = 0u32;
            let res = unsafe {
                DeviceIoControl(
                    HANDLE(f.as_raw_handle()),
                    FSCTL_QUERY_ALLOCATED_RANGES,
                    Some((&q as *const FILE_ALLOCATED_RANGE_BUFFER).cast()),
                    size_of::<FILE_ALLOCATED_RANGE_BUFFER>() as _,
                    Some(out.as_mut_ptr().cast()),
                    (out.len() * size_of::<FILE_ALLOCATED_RANGE_BUFFER>()) as _,
                    Some(&mut returned),
                    None,
                )
            };
            let more = match res {
                Ok(()) => false,
                Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => true,
                Err(e) => panic!("query allocated ranges failed: {e:?}"),
            };
            let count = (returned as usize) / size_of::<FILE_ALLOCATED_RANGE_BUFFER>();
            for r in &out[..count] {
                ranges.push((r.FileOffset as u64, r.Length as u64));
            }
            if !more || count == 0 {
                break;
            }
            let last = &out[count - 1];
            start = (last.FileOffset + last.Length) as u64;
        }
        ranges
    };
    let sha256 = |path: &std::path::Path| -> [u8; 32] {
        let mut f = fs::File::open(path).unwrap();
        let mut h = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
        h.finalize().into()
    };

    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("src");
    let d = t.path().join("dst");
    fs::create_dir(&s).unwrap();

    // 1) 0 字节稀疏文件
    let empty = s.join("empty.bin");
    let f = fs::File::create_new(&empty).unwrap();
    set_sparse(&f);
    drop(f);

    // 2) 簇对齐稀疏文件：空洞 + 数据 + 空洞 + 数据 + 空洞（2 MiB）
    let aligned = s.join("aligned.bin");
    let mut f = fs::File::create_new(&aligned).unwrap();
    set_sparse(&f);
    f.seek(SeekFrom::Start(256 * 1024)).unwrap();
    f.write_all(&[0x11u8; 8192]).unwrap();
    f.seek(SeekFrom::Start(1024 * 1024)).unwrap();
    f.write_all(&[0x22u8; 4096]).unwrap();
    f.set_len(2 * 1024 * 1024).unwrap();
    drop(f);

    // 3) 非对齐稀疏文件（尾部有数据）：空洞 + 数据 + 非对齐尾部数据
    let unaligned_tail_data = s.join("unaligned_data.bin");
    let mut f = fs::File::create_new(&unaligned_tail_data).unwrap();
    set_sparse(&f);
    f.seek(SeekFrom::Start(512 * 1024)).unwrap();
    f.write_all(&[0x33u8; 4096]).unwrap();
    let tail_off = 1024 * 1024 + 17;
    f.seek(SeekFrom::Start(tail_off)).unwrap();
    f.write_all(&[0x44u8; 300]).unwrap();
    drop(f);

    // 4) 非对齐稀疏文件（尾部为空洞）：数据 + 尾部空洞，且清除 ARCHIVE 位测试纯稀疏属性还原
    let unaligned_tail_hole = s.join("unaligned_hole.bin");
    let mut f = fs::File::create_new(&unaligned_tail_hole).unwrap();
    set_sparse(&f);
    f.seek(SeekFrom::Start(256 * 1024)).unwrap();
    f.write_all(&[0x55u8; 4096]).unwrap();
    f.set_len(1024 * 1024 + 317).unwrap();
    drop(f);
    {
        use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_NORMAL, SetFileAttributesW};
        use windows::core::HSTRING;
        unsafe {
            SetFileAttributesW(
                &HSTRING::from(unaligned_tail_hole.as_os_str()),
                FILE_ATTRIBUTE_NORMAL,
            )
            .unwrap();
        }
    }

    let names = [
        "empty.bin",
        "aligned.bin",
        "unaligned_data.bin",
        "unaligned_hole.bin",
    ];
    let expected: Vec<_> = names
        .iter()
        .map(|n| {
            let p = s.join(n);
            (
                *n,
                fs::metadata(&p).unwrap().len(),
                allocated_ranges(&p),
                sha256(&p),
            )
        })
        .collect();

    let e = test_engine();
    let report = e.clone_path(&s, &d).mode(CloneMode::Auto).run().unwrap();
    assert!(report.plan.published);
    assert_eq!(
        report.actual.logical_bytes,
        report.actual.cloned_bytes + report.actual.written_bytes + report.actual.sparse_hole_bytes
    );
    assert!(report.actual.sparse_hole_bytes > 0);
    assert_eq!(report.actual.empty, 1);

    // 删除源目录后，目标仍应完整可读且稀疏属性与区间一致
    fs::remove_dir_all(&s).unwrap();
    for (name, len, src_ranges, src_hash) in expected {
        let p = d.join(name);
        let meta = fs::metadata(&p).unwrap();
        assert_ne!(
            meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE.0,
            0,
            "{name} 应保留稀疏属性"
        );
        assert_eq!(meta.len(), len, "{name} 长度不符");
        let dst_ranges = allocated_ranges(&p);
        assert_eq!(dst_ranges, src_ranges, "{name} 分配区间不一致");
        assert_eq!(sha256(&p), src_hash, "{name} 内容哈希不一致");
    }
}
#[test]
fn junction_and_sparse() {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        System::{
            IO::DeviceIoControl,
            Ioctl::{FSCTL_SET_COMPRESSION, FSCTL_SET_REPARSE_POINT},
        },
    };
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("s");
    let d = t.path().join("d");
    let e = test_engine();
    fs::create_dir(&s).unwrap();
    // 压缩属性（0x0800）仍应被拒绝
    let file = s.join("compressed");
    let f = fs::File::create_new(&file).unwrap();
    let mode: u16 = 1; // COMPRESSION_FORMAT_DEFAULT
    let compressed = unsafe {
        DeviceIoControl(
            HANDLE(f.as_raw_handle()),
            FSCTL_SET_COMPRESSION,
            Some((&mode as *const u16).cast()),
            size_of::<u16>() as _,
            None,
            0,
            Some(&mut 0),
            None,
        )
        .is_ok()
    };
    drop(f);
    if compressed {
        assert_eq!(
            e.clone_path(&file, &d)
                .mode(CloneMode::Auto)
                .plan()
                .unwrap_err()
                .code,
            "UNSUPPORTED_FILE"
        );
    }
    fs::remove_file(file).unwrap();
    let outside = t.path().join("sentinel");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("value"), "safe").unwrap();
    let junction = s.join("link");
    let make_junction = |junction: &std::path::Path| {
        fs::create_dir(junction).unwrap();
        let f = fs::OpenOptions::new()
            .write(true)
            .custom_flags(0x02200000)
            .open(junction)
            .unwrap();
        let target: Vec<_> = format!(r"\??\{}", outside.display())
            .encode_utf16()
            .collect();
        let len = (target.len() * 2) as u16;
        let mut data = vec![3u16, 0xa000, len + 12, 0, 0, len, len + 2, 0];
        data.extend(target);
        data.extend([0, 0]);
        unsafe {
            DeviceIoControl(
                HANDLE(f.as_raw_handle()),
                FSCTL_SET_REPARSE_POINT,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as _,
                None,
                0,
                Some(&mut 0),
                None,
            )
            .unwrap()
        }
        drop(f);
    };
    make_junction(&junction);
    for (a, b) in [
        (&s, d.clone()),
        (&outside, junction.join("new")),
        (&junction, d.clone()),
    ] {
        assert_eq!(
            e.clone_path(a, b)
                .mode(CloneMode::Auto)
                .run()
                .unwrap_err()
                .code,
            "PATH_UNSAFE"
        )
    }
    assert_eq!(fs::read(outside.join("value")).unwrap(), b"safe");
    assert_eq!(outside.read_dir().unwrap().count(), 1);
    fs::remove_dir(&junction).unwrap();
    // 扫描完成后替换尚未重新打开的源子目录。
    fs::create_dir(&junction).unwrap();
    fs::write(junction.join("value"), "original").unwrap();
    let moved = t.path().join("moved");
    let err = e
        .clone_path(&s, &d)
        .mode(CloneMode::Copy)
        .on_progress(|p| {
            if p.stage == "plan" {
                fs::rename(&junction, &moved).unwrap();
                make_junction(&junction);
            }
        })
        .run()
        .unwrap_err();
    assert!(
        matches!(err.code, "SOURCE_CHANGED" | "PATH_UNSAFE"),
        "{err:?}"
    );
    assert!(!d.exists());
    fs::remove_dir(&junction).unwrap();
    fs::rename(&moved, &junction).unwrap();
    // 发布及清理前插入外来 Junction，禁止发布，也不能沿链接清理。
    for cancel in [false, true] {
        let token = CancelToken::default();
        let err = e
            .clone_path(&s, &d)
            .mode(CloneMode::Copy)
            .cancel_token(token.clone())
            .on_progress(|p| {
                if p.stage == "publish" {
                    let stage = t
                        .path()
                        .read_dir()
                        .unwrap()
                        .map(|v| v.unwrap().path())
                        .find(|v| {
                            v.file_name()
                                .unwrap()
                                .to_string_lossy()
                                .starts_with(".yugfs-")
                        })
                        .unwrap();
                    make_junction(&stage.join("extra"));
                    if cancel {
                        token.cancel()
                    }
                }
            })
            .run()
            .unwrap_err();
        assert_eq!(
            err.code,
            if cancel { "CANCELLED" } else { "PATH_UNSAFE" },
            "{err:?}"
        );
        let report = err.data.unwrap();
        let residual = std::path::Path::new(report["cleanup"]["residual"].as_str().unwrap());
        assert_eq!(fs::read(outside.join("value")).unwrap(), b"safe");
        assert!(!d.exists());
        fs::remove_dir(residual.join("extra")).unwrap();
        fs::remove_dir(residual).unwrap();
    }
}
#[test]
fn stale_preview_and_writers() {
    let t = tempfile::tempdir().unwrap();
    let e = test_engine();
    let s = t.path().join("source");
    let d = t.path().join("dest");
    fs::write(&s, "first").unwrap();
    let req = e.clone_path(&s, &d).mode(CloneMode::Copy);
    assert_eq!(req.plan().unwrap().planned.logical_bytes, 5);
    let writer = fs::OpenOptions::new().write(true).open(&s).unwrap();
    assert_eq!(req.run().unwrap_err().code, "FILE_IN_USE");
    assert!(!d.exists());
    drop(writer);
    fs::write(&s, "updated").unwrap();
    assert_eq!(req.run().unwrap().actual.logical_bytes, 7);
    assert_eq!(fs::read(d).unwrap(), b"updated");
}

#[test]
fn preserve_internal_hardlinks_keeps_alias_semantics_and_isolates_source() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx},
    };

    let nlinks = |p: &std::path::Path| -> u32 {
        let f = fs::File::open(p).unwrap();
        let mut st = FILE_STANDARD_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(f.as_raw_handle()),
                FileStandardInfo,
                (&mut st as *mut FILE_STANDARD_INFO).cast(),
                size_of_val(&st) as u32,
            )
            .unwrap();
        }
        st.NumberOfLinks
    };

    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    let dst = t.path().join("dst");
    fs::create_dir_all(src.join("sub")).unwrap();
    let a = src.join("a.bin");
    let b = src.join("sub/b.bin");
    let c = src.join("c.bin");
    fs::write(&a, vec![0x33u8; 8192]).unwrap();
    fs::hard_link(&a, &b).unwrap();
    fs::hard_link(&a, &c).unwrap();

    let e = test_engine();
    let rep = e
        .clone_path(&src, &dst)
        .mode(CloneMode::Copy)
        .hardlink_policy(HardlinkPolicy::PreserveInternal)
        .run()
        .unwrap();
    assert!(rep.plan.published);
    assert_eq!(rep.actual.copied, 1);
    assert_eq!(rep.actual.hardlinked, 2);
    assert_eq!(rep.actual.unfinished, 0);
    assert_eq!(rep.actual.logical_bytes, 8192);

    let da = dst.join("a.bin");
    let db = dst.join("sub/b.bin");
    let dc = dst.join("c.bin");
    assert_eq!(nlinks(&da), 3);
    assert_eq!(nlinks(&db), 3);
    assert_eq!(nlinks(&dc), 3);

    // 1. 目标内部修改一个别名，同组其他别名可见（保持原硬链接语义）。
    fs::write(&db, b"mutated-in-dst").unwrap();
    assert_eq!(fs::read(&da).unwrap(), b"mutated-in-dst");
    assert_eq!(fs::read(&dc).unwrap(), b"mutated-in-dst");

    // 2. 源文件完全隔离未受影响。
    assert_eq!(fs::read(&a).unwrap(), vec![0x33u8; 8192]);
    assert_eq!(nlinks(&a), 3);

    // 3. 存在树外硬链接时一律拒绝（UNSUPPORTED_FILE）。
    let outside = t.path().join("outside.bin");
    fs::hard_link(&a, &outside).unwrap();
    let dst2 = t.path().join("dst2");
    let err = e
        .clone_path(&src, &dst2)
        .mode(CloneMode::Copy)
        .hardlink_policy(HardlinkPolicy::PreserveInternal)
        .run()
        .unwrap_err();
    assert_eq!(err.code, "UNSUPPORTED_FILE");
    assert!(!dst2.exists());
    fs::remove_file(&outside).unwrap();
}

#[test]
fn batch_plan_and_execute_files_dirs_readonly_and_security() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    let dst = t.path().join("dst");
    fs::create_dir_all(src.join("assets/img")).unwrap();
    fs::create_dir_all(&dst).unwrap();

    fs::write(src.join("small.txt"), b"hello").unwrap();
    let ro_file = src.join("readonly.cfg");
    fs::write(&ro_file, b"secret-cfg").unwrap();
    let mut perms = fs::metadata(&ro_file).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&ro_file, perms).unwrap();
    fs::write(src.join("assets/img/logo.bin"), vec![0x77u8; 12288]).unwrap();

    let entries = vec![
        BatchEntry {
            src_rel: "small.txt".into(),
            dst_rel: "small.txt".into(),
            kind: BatchEntryKind::File,
        },
        BatchEntry {
            src_rel: "readonly.cfg".into(),
            dst_rel: "nested/readonly.cfg".into(),
            kind: BatchEntryKind::File,
        },
        BatchEntry {
            src_rel: "assets".into(),
            dst_rel: "assets".into(),
            kind: BatchEntryKind::Directory,
        },
    ];
    let opts = BatchOptions {
        mode: CloneMode::Copy,
        hardlink_policy: HardlinkPolicy::PreserveInternal,
        allow_internal_junctions: false,
        min_clone_bytes: None,
        collect_readonly_paths: true,
        cancel: CancelToken::default(),
    };

    let e = test_engine();
    let plan = e.plan_batch(&src, &dst, &entries, &opts).unwrap();
    assert_eq!(plan.entries, 3);
    assert_eq!(plan.planned.logical_bytes, 5 + 10 + 12288);

    let rep = e.execute_batch(&src, &dst, &entries, &opts).unwrap();
    assert_eq!(rep.actual.logical_bytes, 5 + 10 + 12288);
    assert_eq!(fs::read(dst.join("small.txt")).unwrap(), b"hello");
    assert_eq!(
        fs::read(dst.join("nested/readonly.cfg")).unwrap(),
        b"secret-cfg"
    );
    assert_eq!(
        fs::read(dst.join("assets/img/logo.bin")).unwrap(),
        vec![0x77u8; 12288]
    );
    assert!(
        rep.original_readonly_paths
            .contains(&"nested/readonly.cfg".to_string())
    );

    // 路径穿越必须被拒绝
    let bad = vec![BatchEntry {
        src_rel: "../escape".into(),
        dst_rel: "escape".into(),
        kind: BatchEntryKind::File,
    }];
    assert_eq!(
        e.plan_batch(&src, &dst, &bad, &opts).unwrap_err().code,
        "PATH_UNSAFE"
    );

    // 清除只读位以便 tempdir 清理
    #[allow(clippy::permissions_set_readonly_false)]
    for p in [&ro_file, &dst.join("nested/readonly.cfg")] {
        let mut perms = fs::metadata(p).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(p, perms).unwrap();
    }
}

#[test]
fn preserve_internal_hardlinks_readonly_success_and_cancel_cleanup() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    let dst = t.path().join("dst");
    fs::create_dir_all(src.join("sub")).unwrap();
    let a = src.join("ro_a.bin");
    let b = src.join("sub/ro_b.bin");
    fs::write(&a, vec![0x44u8; 4096]).unwrap();
    fs::hard_link(&a, &b).unwrap();
    let mut perms = fs::metadata(&a).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&a, perms).unwrap();

    let e = test_engine();

    // 1. publish 阶段取消：只读闭合硬链接组在 Stage::cleanup 下应无残留、无权限报错
    let token = CancelToken::default();
    let err = e
        .clone_path(&src, &dst)
        .mode(CloneMode::Copy)
        .hardlink_policy(HardlinkPolicy::PreserveInternal)
        .cancel_token(token.clone())
        .on_progress(|p| {
            if p.stage == "publish" {
                token.cancel();
            }
        })
        .run()
        .unwrap_err();
    assert_eq!(err.code, "CANCELLED");
    assert!(
        err.data.as_ref().unwrap()["cleanup"]["residual"].is_null(),
        "{err:?}"
    );
    assert!(!dst.exists());

    // 2. 正常执行：只读闭合硬链接组在目标内重建且保留只读位
    let rep = e
        .clone_path(&src, &dst)
        .mode(CloneMode::Copy)
        .hardlink_policy(HardlinkPolicy::PreserveInternal)
        .run()
        .unwrap();
    assert!(rep.plan.published);
    assert_eq!(rep.actual.copied, 1);
    assert_eq!(rep.actual.hardlinked, 1);
    assert!(
        fs::metadata(dst.join("ro_a.bin"))
            .unwrap()
            .permissions()
            .readonly()
    );
    assert!(
        fs::metadata(dst.join("sub/ro_b.bin"))
            .unwrap()
            .permissions()
            .readonly()
    );

    // 清理只读位以便 tempdir 删除
    #[allow(clippy::permissions_set_readonly_false)]
    for p in [&a, &dst.join("ro_a.bin")] {
        let mut perms = fs::metadata(p).unwrap().permissions();
        perms.set_readonly(false);
        fs::set_permissions(p, perms).unwrap();
    }
}

#[test]
fn batch_file_hardlinks_rejects_external_and_preserves_internal() {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx},
    };

    let nlinks = |p: &std::path::Path| -> u32 {
        let f = fs::File::open(p).unwrap();
        let mut st = FILE_STANDARD_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                HANDLE(f.as_raw_handle()),
                FileStandardInfo,
                (&mut st as *mut FILE_STANDARD_INFO).cast(),
                size_of_val(&st) as u32,
            )
            .unwrap();
        }
        st.NumberOfLinks
    };

    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src");
    let dst = t.path().join("dst");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir_all(&dst).unwrap();

    let a = src.join("hl_a.bin");
    let b = src.join("sub/hl_b.bin");
    fs::write(&a, vec![0x66u8; 4096]).unwrap();
    fs::hard_link(&a, &b).unwrap();

    let opts = BatchOptions {
        mode: CloneMode::Copy,
        hardlink_policy: HardlinkPolicy::PreserveInternal,
        allow_internal_junctions: false,
        min_clone_bytes: None,
        collect_readonly_paths: false,
        cancel: CancelToken::default(),
    };
    let e = test_engine();

    // 1. 仅传硬链接组中的一个成员（相当于存在外部硬链接）-> plan_batch 和 execute_batch 必须拒绝
    let partial = vec![BatchEntry {
        src_rel: "hl_a.bin".into(),
        dst_rel: "hl_a.bin".into(),
        kind: BatchEntryKind::File,
    }];
    assert_eq!(
        e.plan_batch(&src, &dst, &partial, &opts).unwrap_err().code,
        "UNSUPPORTED_FILE"
    );
    assert_eq!(
        e.execute_batch(&src, &dst, &partial, &opts)
            .unwrap_err()
            .code,
        "UNSUPPORTED_FILE"
    );

    // 2. 传入完整闭合硬链接组 -> PreserveInternal 重建目标内硬链接并保持源目标写隔离
    let full = vec![
        BatchEntry {
            src_rel: "hl_a.bin".into(),
            dst_rel: "hl_a.bin".into(),
            kind: BatchEntryKind::File,
        },
        BatchEntry {
            src_rel: "sub/hl_b.bin".into(),
            dst_rel: "sub/hl_b.bin".into(),
            kind: BatchEntryKind::File,
        },
    ];
    let plan = e.plan_batch(&src, &dst, &full, &opts).unwrap();
    assert_eq!(plan.planned.copied, 1);
    assert_eq!(plan.planned.hardlinked, 1);

    let rep = e.execute_batch(&src, &dst, &full, &opts).unwrap();
    assert_eq!(rep.actual.copied, 1);
    assert_eq!(rep.actual.hardlinked, 1);
    assert_eq!(nlinks(&dst.join("hl_a.bin")), 2);
    assert_eq!(nlinks(&dst.join("sub/hl_b.bin")), 2);

    // 修改目标别名，目标同组可见、源文件隔离
    fs::write(dst.join("sub/hl_b.bin"), b"batch-mutated").unwrap();
    assert_eq!(fs::read(dst.join("hl_a.bin")).unwrap(), b"batch-mutated");
    assert_eq!(fs::read(&a).unwrap(), vec![0x66u8; 4096]);
}
