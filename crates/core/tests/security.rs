use std::{
    fs,
    os::windows::io::{FromRawHandle, OwnedHandle},
};
use windows::Win32::{
    Foundation::HANDLE,
    Security::*,
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};
use yugfs_core::volume;

#[test]
fn restricted_token_is_denied_before_creation() {
    let t = tempfile::tempdir().unwrap();
    let path = t.path().join("storage.vhdx");
    // 即使权限检查回归，也只能碰到已占用的同名文件。
    fs::write(&path, b"sentinel").unwrap();
    let err = std::thread::scope(|scope| {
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
                let result = volume::create(t.path(), 52 << 30);
                RevertToSelf().unwrap();
                result.unwrap_err()
            })
            .join()
            .unwrap()
    });
    assert_eq!(err.code, "ACCESS_DENIED");
    assert_eq!(err.stage, "preflight");
    assert_eq!(fs::read(path).unwrap(), b"sentinel");
    assert_eq!(t.path().read_dir().unwrap().count(), 1);
}
