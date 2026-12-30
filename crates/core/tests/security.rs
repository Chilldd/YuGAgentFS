use std::{
    fs,
    os::windows::io::{FromRawHandle, OwnedHandle},
    path::PathBuf,
};
use windows::Win32::{
    Foundation::HANDLE,
    Security::*,
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};
use yugfs_core::{CloneMode, Engine, volume};

fn run_as_restricted<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    yugfs_core::stats::suppress_unisolated_env_stats();
    std::thread::scope(|scope| {
        scope
            .spawn(|| unsafe {
                let mut sid = [0u64; 10];
                let ptr = PSID(sid.as_mut_ptr().cast());
                CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(ptr), &mut 80).unwrap();
                let mut token = HANDLE::default();
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE | TOKEN_QUERY,
                    &mut token,
                )
                .unwrap();
                let _token = OwnedHandle::from_raw_handle(token.0);
                let mut restricted = HANDLE::default();
                CreateRestrictedToken(
                    token,
                    DISABLE_MAX_PRIVILEGE,
                    Some(&[SID_AND_ATTRIBUTES {
                        Sid: ptr,
                        Attributes: 0,
                    }]),
                    None,
                    None,
                    &mut restricted,
                )
                .unwrap();
                let _restricted = OwnedHandle::from_raw_handle(restricted.0);
                ImpersonateLoggedOnUser(restricted).unwrap();
                let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
                RevertToSelf().unwrap();
                match out {
                    Ok(v) => v,
                    Err(p) => std::panic::resume_unwind(p),
                }
            })
            .join()
            .unwrap()
    })
}

#[test]
fn restricted_token_is_denied_before_creation() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("storage.vhdx");
    // 即使权限检查回归，也只能碰到已占用的同名文件。
    fs::write(&path, b"sentinel").unwrap();
    let err = run_as_restricted(|| volume::create(t.path(), 52 << 30).unwrap_err());
    assert_eq!(err.code, "ACCESS_DENIED");
    assert_eq!(err.stage, "preflight");
    assert_eq!(fs::read(path).unwrap(), b"sentinel");
    assert_eq!(t.path().read_dir().unwrap().count(), 1);
}

#[test]
fn restricted_token_allows_daily_clone_and_list_while_denying_mount() {
    let t = tempfile::tempdir().unwrap();
    let src = t.path().join("src.bin");
    let dst = t.path().join("dst.bin");
    fs::write(&src, b"non-admin-daily-copy").unwrap();

    run_as_restricted(|| {
        assert!(!volume::is_admin());
        let cap = Engine::new().inspect_volume(t.path()).unwrap();
        assert!(!cap.volume.is_empty());
        let report = Engine::new()
            .clone_path(&src, &dst)
            .mode(CloneMode::Auto)
            .run()
            .unwrap();
        assert!(report.plan.published);
        assert_eq!(fs::read(&dst).unwrap(), b"non-admin-daily-copy");
        let inv = volume::list().unwrap();
        assert!(inv.volumes.iter().all(|v| !v.volume_id.is_empty()));

        let am_enable_err = volume::enable_auto_mount("deadbeef").unwrap_err();
        assert_eq!(am_enable_err.code, "ACCESS_DENIED");
        assert_eq!(am_enable_err.stage, "preflight");

        let am_disable_err = volume::disable_auto_mount("deadbeef").unwrap_err();
        assert_eq!(am_disable_err.code, "ACCESS_DENIED");
        assert_eq!(am_disable_err.stage, "preflight");

        let am_status = volume::auto_mount_status("deadbeef").unwrap();
        assert!(!am_status.enabled);
    });
}

#[test]
#[ignore = "需要明确授权的已挂载 ReFS 隔离镜像，验证非管理员日常受管卷访问"]
fn restricted_token_works_on_mounted_managed_refs_volume() {
    let key = std::env::var("YUGFS_TEST_ID").expect("需指定隔离测试卷");
    let vol_admin = volume::info(&key).unwrap();
    assert!(vol_admin.managed && vol_admin.mounted && vol_admin.mounts.len() == 1);
    let mount = PathBuf::from(&vol_admin.mounts[0]);
    let lab = tempfile::tempdir_in(&mount).unwrap();
    let src = lab.path().join("refs-src.bin");
    let dst = lab.path().join("refs-dst.bin");
    fs::write(&src, vec![0x5Au8; 8192]).unwrap();

    // 在受限（非管理员）令牌下，受管卷只读查询、块克隆和工作空间列表均可正常执行，但 volume mount 仍拒绝。
    run_as_restricted(|| {
        assert!(!volume::is_admin());
        let mount_err = volume::mount(&key).unwrap_err();
        assert_eq!(mount_err.code, "ACCESS_DENIED");
        assert_eq!(mount_err.stage, "preflight");

        let info = volume::info(&key).unwrap();
        assert!(info.managed && info.mounted);
        assert!(info.capabilities.as_ref().unwrap().can_clone());

        let report = Engine::new().clone_path(&src, &dst).run().unwrap();
        assert!(report.plan.published);
        assert_eq!(report.actual.cloned_bytes, 8192);
        assert_eq!(fs::read(&dst).unwrap(), vec![0x5Au8; 8192]);
    });
}
