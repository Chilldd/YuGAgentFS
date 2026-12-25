use crate::{storage::platform::*, *};
use std::{fs::OpenOptions, os::windows::fs::OpenOptionsExt, path::Path};
use windows::{
    Win32::{
        Foundation::*,
        Security::*,
        Storage::{FileSystem::*, Vhd::*},
        System::{IO::DeviceIoControl, Ioctl::VOLUME_DISK_EXTENTS},
    },
    core::{HSTRING, PWSTR},
};
fn text(b: &[u16]) -> String {
    String::from_utf16_lossy(b.split(|v| *v == 0).next().unwrap_or_default())
}
pub fn refs() -> Result<Vec<Capabilities>> {
    let mut result = vec![];
    let mut b = [0; 128];
    unsafe {
        let h = FindFirstVolumeW(&mut b)?;
        let end = loop {
            let guid = text(&b);
            if let Ok(v) = describe(&guid)
                && v.file_system == "ReFS"
            {
                result.push(v)
            }
            if let Err(e) = FindNextVolumeW(h, &mut b) {
                break e;
            }
        };
        FindVolumeClose(h)?;
        if end.code() != ERROR_NO_MORE_FILES.to_hresult() {
            return Err(end.into());
        }
    }
    Ok(result)
}
pub fn mounts(guid: &str) -> Result<Vec<String>> {
    let mut b = vec![0; 32768];
    unsafe { GetVolumePathNamesForVolumeNameW(&HSTRING::from(guid), Some(&mut b), &mut 0)? }
    Ok(b.split(|v| *v == 0)
        .take_while(|s| !s.is_empty())
        .map(text)
        .collect())
}
pub fn admin() -> Result<()> {
    unsafe {
        let mut sid = [0u64; 10];
        let ptr = PSID(sid.as_mut_ptr().cast());
        CreateWellKnownSid(WinBuiltinAdministratorsSid, None, Some(ptr), &mut 80)?;
        let mut member = windows::core::BOOL::default();
        CheckTokenMembership(None, ptr, &mut member)?;
        if !member.as_bool() {
            return Err(Error::new("ACCESS_DENIED", "preflight", "请使用管理员令牌"));
        }
    }
    Ok(())
}
pub fn guid(p: &Path) -> Result<String> {
    let mut buf = [0; 128];
    unsafe { GetVolumeNameForVolumeMountPointW(&mount_path(p), &mut buf)? }
    Ok(text(&buf))
}
pub fn mount_path(p: &Path) -> HSTRING {
    HSTRING::from(format!("{}\\", p.display()))
}
pub fn mount(p: &Path, vol: &str) -> Result<()> {
    unsafe { SetVolumeMountPointW(&mount_path(p), &HSTRING::from(vol))? }
    if guid(p)? != vol {
        return Err(unsafe_path("挂载卷 GUID 不匹配"));
    }
    Ok(())
}
pub fn image_info(p: &Path) -> Result<(Id, u64, u64)> {
    let f = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(p)?;
    reject_link(&f)?;
    let mut st = FILE_STANDARD_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle(&f),
            FileStandardInfo,
            (&mut st as *mut FILE_STANDARD_INFO).cast(),
            size_of_val(&st) as _,
        )?
    }
    Ok((id(&f)?, st.EndOfFile as _, st.AllocationSize as _))
}
pub fn image_sparse(p: &Path) -> Result<bool> {
    let f = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .share_mode(7)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(p)?;
    reject_link(&f)?;
    Ok(basic(&f)?.FileAttributes & FILE_ATTRIBUTE_SPARSE_FILE.0 != 0)
}
fn ty() -> VIRTUAL_STORAGE_TYPE {
    VIRTUAL_STORAGE_TYPE {
        DeviceId: 3,
        VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    }
}
pub(super) struct Disk(pub(super) HANDLE);
impl Drop for Disk {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
impl Disk {
    pub fn create(path: &Path, size: u64) -> Result<Self> {
        let mut h = HANDLE::default();
        let mut p = CREATE_VIRTUAL_DISK_PARAMETERS {
            Version: CREATE_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        p.Anonymous.Version1 = CREATE_VIRTUAL_DISK_PARAMETERS_0_0 {
            MaximumSize: size,
            ..Default::default()
        };
        unsafe {
            CreateVirtualDisk(
                &ty(),
                &HSTRING::from(path.as_os_str()),
                VIRTUAL_DISK_ACCESS_ALL,
                None,
                CREATE_VIRTUAL_DISK_FLAG_NONE,
                0,
                &p,
                None,
                &mut h,
            )
            .ok()?
        }
        Ok(Self(h))
    }
    pub fn open(path: &Path, write: bool) -> Result<Self> {
        // 查询物理路径所需的句柄会与其他查询短时互斥。仅重试只读打开，不重试磁盘写入。
        let start = std::time::Instant::now();
        loop {
            match Self::open_once(path, write) {
                Err(e)
                    if !write
                        && matches!(e.os_code, Some(5 | 32))
                        && start.elapsed() < std::time::Duration::from_millis(500) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                result => return result,
            }
        }
    }
    fn open_once(path: &Path, write: bool) -> Result<Self> {
        let mut h = HANDLE::default();
        let p = OPEN_VIRTUAL_DISK_PARAMETERS {
            Version: OPEN_VIRTUAL_DISK_VERSION_1,
            ..Default::default()
        };
        unsafe {
            OpenVirtualDisk(
                &ty(),
                &HSTRING::from(path.as_os_str()),
                if write {
                    VIRTUAL_DISK_ACCESS_ALL
                } else {
                    VIRTUAL_DISK_ACCESS_GET_INFO | VIRTUAL_DISK_ACCESS_DETACH
                },
                OPEN_VIRTUAL_DISK_FLAG_NONE,
                Some(&p),
                &mut h,
            )
            .ok()?
        }
        Ok(Self(h))
    }
    pub fn attach(&self) -> Result<()> {
        unsafe {
            AttachVirtualDisk(
                self.0,
                None,
                ATTACH_VIRTUAL_DISK_FLAG_NO_DRIVE_LETTER
                    | ATTACH_VIRTUAL_DISK_FLAG_PERMANENT_LIFETIME,
                0,
                None,
                None,
            )
            .ok()?
        }
        Ok(())
    }
    pub fn identity(&self) -> Result<String> {
        let mut v = GET_VIRTUAL_DISK_INFO {
            Version: GET_VIRTUAL_DISK_INFO_VIRTUAL_DISK_ID,
            ..Default::default()
        };
        unsafe {
            GetVirtualDiskInformation(self.0, &mut (size_of_val(&v) as u32), &mut v, None).ok()?;
            Ok(format!("{:?}", v.Anonymous.VirtualDiskId))
        }
    }
    pub fn number(&self) -> Result<u32> {
        let mut buf = [0u16; 256];
        unsafe { GetVirtualDiskPhysicalPath(self.0, &mut 512, PWSTR(buf.as_mut_ptr())).ok()? }
        text(&buf)
            .to_ascii_lowercase()
            .strip_prefix(r"\\.\physicaldrive")
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| unsafe_path("虚拟磁盘路径异常"))
    }
    pub fn extent(&self, vol: &str) -> Result<(u64, u64)> {
        if !vol.starts_with(r"\\?\Volume{")
            || !vol.ends_with("}\\")
            || vol.len() != 49
            || !vol.as_bytes()[11..47]
                .iter()
                .copied()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
        {
            return Err(unsafe_path("无效的卷 GUID"));
        }
        let f = OpenOptions::new()
            .access_mode(0)
            .share_mode(7)
            .open(vol.trim_end_matches('\\'))?;
        let mut ex = VOLUME_DISK_EXTENTS::default();
        let mut len = 0;
        unsafe {
            DeviceIoControl(
                handle(&f),
                0x560000,
                None,
                0,
                Some((&mut ex as *mut VOLUME_DISK_EXTENTS).cast()),
                size_of_val(&ex) as _,
                Some(&mut len),
                None,
            )?
        }
        let e = ex.Extents[0];
        if len as usize != size_of_val(&ex)
            || ex.NumberOfDiskExtents != 1
            || e.DiskNumber != self.number()?
            || e.StartingOffset <= 0
            || e.ExtentLength <= 0
        {
            return Err(unsafe_path("卷区段与虚拟磁盘不匹配"));
        }
        Ok((e.StartingOffset as _, e.ExtentLength as _))
    }
}
#[cfg(test)]
impl Disk {
    // 只供单独授权的验证使用。任何一步出错立即保留现场，不在 Drop 中补做分离。
    pub(super) fn safely_detach(&self, vol: &str, path: &Path) -> Result<()> {
        use windows::Win32::System::Ioctl::{FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME};
        if guid(path)? != vol || mounts(vol)? != [format!("{}\\", path.display())] {
            return Err(unsafe_path("挂载点不唯一或不匹配"));
        }
        self.extent(vol)?;
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(3)
            .open(vol.trim_end_matches('\\'))?;
        f.sync_all()?;
        unsafe {
            DeviceIoControl(
                handle(&f),
                FSCTL_LOCK_VOLUME,
                None,
                0,
                None,
                0,
                Some(&mut 0),
                None,
            )
            .map_err(|e| Error::from(e).stage("lock"))?;
            DeviceIoControl(
                handle(&f),
                FSCTL_DISMOUNT_VOLUME,
                None,
                0,
                None,
                0,
                Some(&mut 0),
                None,
            )?;
            DeleteVolumeMountPointW(&mount_path(path))?;
            drop(f);
            DetachVirtualDisk(self.0, DETACH_VIRTUAL_DISK_FLAG_NONE, 0).ok()?;
        }
        Ok(())
    }
}
