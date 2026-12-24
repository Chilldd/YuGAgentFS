use std::fs;
use yugfs_core::*;
#[test]
fn preview_is_read_only() {
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("源");
    let d = t.path().join("目标");
    fs::create_dir(&s).unwrap();
    fs::write(s.join("1"), [0; 1000]).unwrap();
    let e = Engine::new();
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
    let e = Engine::new();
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
    let e = Engine::new();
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
    let e = Engine::new();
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
        let e = Engine::new();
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
            let run = Engine::new().clone_path(&s, &d).mode(CloneMode::Copy).run();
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
    let e = Engine::new();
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
    let e = Engine::new();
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
fn junction_and_sparse() {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows::Win32::{
        Foundation::HANDLE,
        System::{
            IO::DeviceIoControl,
            Ioctl::{FSCTL_SET_REPARSE_POINT, FSCTL_SET_SPARSE},
        },
    };
    let t = tempfile::tempdir().unwrap();
    let s = t.path().join("s");
    let d = t.path().join("d");
    let e = Engine::new();
    fs::create_dir(&s).unwrap();
    let file = s.join("sparse");
    let f = fs::File::create_new(&file).unwrap();
    unsafe {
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
        .unwrap()
    }
    drop(f);
    assert_eq!(
        e.clone_path(&file, &d)
            .mode(CloneMode::Auto)
            .plan()
            .unwrap_err()
            .code,
        "UNSUPPORTED_FILE"
    );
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
    let e = Engine::new();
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
