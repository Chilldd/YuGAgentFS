use super::Capabilities;
pub(crate) use super::path_identity::{
    canonical_path_key, path_eq as paths_equal, path_is_within, paths_overlap,
};
use crate::{Error, Result, unsafe_path};
use std::{
    fs::{File, OpenOptions},
    io,
    mem::offset_of,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Path, PathBuf},
};
use windows::{
    Wdk::{Foundation::OBJECT_ATTRIBUTES, Storage::FileSystem as nt},
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        Storage::FileSystem::*,
        System::IO::IO_STATUS_BLOCK,
    },
    core::{HSTRING, PWSTR},
};

pub(crate) fn handle(f: &File) -> HANDLE {
    HANDLE(f.as_raw_handle())
}
pub fn name(s: &str) -> Result<()> {
    let base = s
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if s.is_empty()
        || s.ends_with([' ', '.'])
        || s.contains([':', '/', '\\', '*', '?', '"', '<', '>', '|'])
        || s.chars().any(char::is_control)
        || matches!(
            base.as_str(),
            "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$" | "CLOCK$"
        )
        || ["COM", "LPT"].iter().any(|x| {
            base.strip_prefix(x)
                .is_some_and(|v| v.chars().count() == 1 && "0123456789¹²³".contains(v))
        })
    {
        return Err(unsafe_path("拒绝设备名、路径穿越、数据流或含糊的名称").at(s));
    }
    Ok(())
}
pub(crate) fn local(p: &Path) -> Result<PathBuf> {
    let raw = p
        .to_str()
        .ok_or_else(|| unsafe_path("路径编码无效"))?
        .replace('/', "\\");
    let s = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let drive = s.as_bytes().get(1) == Some(&b':');
    if s.is_empty()
        || s.starts_with('\\')
        || drive && (!s.as_bytes()[0].is_ascii_alphabetic() || !s[2..].starts_with('\\'))
        || (!drive && s != raw)
    {
        return Err(unsafe_path("仅支持本地路径").at(p));
    }
    for part in (if drive { &s[3..] } else { s })
        .split('\\')
        .filter(|v| !v.is_empty() && *v != ".")
    {
        name(part)?
    }
    let abs = std::path::absolute(s)?;
    if !matches!(abs.components().next(),Some(std::path::Component::Prefix(v)) if matches!(v.kind(),std::path::Prefix::Disk(_)))
    {
        return Err(unsafe_path("拒绝网络和设备路径"));
    }
    Ok(abs)
}
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct Id(pub u64, pub [u8; 16]);
fn info<T: Default>(f: &File, class: FILE_INFO_BY_HANDLE_CLASS) -> Result<T> {
    let mut v = T::default();
    unsafe {
        GetFileInformationByHandleEx(
            handle(f),
            class,
            (&mut v as *mut T).cast(),
            size_of::<T>() as _,
        )?;
    }
    Ok(v)
}
pub(crate) fn id(f: &File) -> Result<Id> {
    let i: FILE_ID_INFO = info(f, FileIdInfo)?;
    Ok(Id(i.VolumeSerialNumber, i.FileId.Identifier))
}
pub fn basic(f: &File) -> Result<FILE_BASIC_INFO> {
    info(f, FileBasicInfo)
}
pub(crate) fn standard_info(f: &File) -> Result<FILE_STANDARD_INFO> {
    info(f, FileStandardInfo)
}
pub fn is_link(f: &File) -> Result<bool> {
    Ok(basic(f)?.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0)
}
pub fn reject_link(f: &File) -> Result<()> {
    if is_link(f)? {
        return Err(unsafe_path("拒绝重解析点"));
    }
    Ok(())
}
// 只传一个已经校验的名称。内核从仍打开的父句柄解析，不经由盘符或可替换的绝对路径。
pub fn child(parent: &File, s: &str, create_dir: Option<bool>, read: bool) -> Result<File> {
    open_relative(parent, s, create_dir, read, FILE_ACCESS_RIGHTS(0))
}
pub fn reopen_owned(parent: &File, s: &str) -> Result<File> {
    open_relative(parent, s, None, false, DELETE)
}
/// 以独占共享模式（`share = 0`）按相对父句柄打开普通文件用于安全核验与删除：
/// 同时请求 `FILE_READ_ATTRIBUTES | FILE_READ_DATA | DELETE | SYNCHRONIZE` 且不跟随重解析点；
/// 若文件正被用户或外部程序打开，将返回 `SHARING_VIOLATION` 从而保守保留，
/// 若成功打开，则在核验 `Id`/元数据/SHA-256 与执行 `remove` 之间彻底消除并发修改 TOCTOU。
pub(crate) fn reopen_owned_exclusive(parent: &File, s: &str) -> Result<File> {
    name(s)?;
    let mut buf: Vec<_> = s.encode_utf16().collect();
    let len = u16::try_from(buf.len() * 2).map_err(|_| unsafe_path("名称过长"))?;
    let mut us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(buf.as_mut_ptr()),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as _,
        RootDirectory: handle(parent),
        ObjectName: &mut us,
        Attributes: OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let opts = nt::FILE_OPEN_REPARSE_POINT
        | nt::FILE_SYNCHRONOUS_IO_NONALERT
        | nt::FILE_NON_DIRECTORY_FILE;
    let access = FILE_READ_ATTRIBUTES | FILE_READ_DATA | DELETE | SYNCHRONIZE;
    let share = FILE_SHARE_NONE;
    let file = unsafe {
        let status = nt::NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            nt::FILE_OPEN,
            opts,
            None,
            0,
        );
        if status.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(status) as i32).into());
        }
        File::from_raw_handle(h.0)
    };
    reject_link(&file)?;
    Ok(file)
}
/// 计算已打开文件句柄的完整 SHA-256 内容摘要（从偏移 0 流式读取，不修改文件内容或修改时间）。
pub(crate) fn sha256_file_handle(f: &File) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};
    let mut reader = f;
    reader.seek(SeekFrom::Start(0))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}
/// 按固定缓冲逐块比较两个已打开文件句柄的字节内容是否完全一致（仅供异常恢复/回滚核验使用）。
pub(crate) fn files_content_equal(a: &File, b: &File, expected_len: u64) -> Result<bool> {
    compare_file_contents(a, b, expected_len, &crate::CancelToken::default(), &mut 0)
}
pub(crate) fn compare_file_contents(
    a: &File,
    b: &File,
    expected_len: u64,
    cancel: &crate::CancelToken,
    read: &mut u64,
) -> Result<bool> {
    let mut buf_a = vec![0u8; 256 * 1024];
    let mut buf_b = vec![0u8; 256 * 1024];
    compare_file_contents_with_bufs(a, b, expected_len, cancel, read, &mut buf_a, &mut buf_b)
}

/// 复用调用方读写缓冲区逐字节比对两个文件内容，避免每文件重复分配 512 KiB。
pub(crate) fn compare_file_contents_with_bufs(
    a: &File,
    b: &File,
    expected_len: u64,
    cancel: &crate::CancelToken,
    read: &mut u64,
    buf_a: &mut [u8],
    buf_b: &mut [u8],
) -> Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let st_a = standard_info(a)?;
    let st_b = standard_info(b)?;
    if st_a.Directory || st_b.Directory {
        return Ok(false);
    }
    let len_a = u64::try_from(st_a.EndOfFile).unwrap_or(u64::MAX);
    let len_b = u64::try_from(st_b.EndOfFile).unwrap_or(u64::MAX);
    if len_a != expected_len || len_b != expected_len {
        return Ok(false);
    }
    if expected_len == 0 {
        return Ok(true);
    }
    let mut ra = a;
    let mut rb = b;
    ra.seek(SeekFrom::Start(0))?;
    rb.seek(SeekFrom::Start(0))?;
    let cap = buf_a.len().min(buf_b.len()).max(1);
    let mut remaining = expected_len;
    while remaining > 0 {
        let chunk = remaining.min(cap as u64) as usize;
        cancel.check()?;
        ra.read_exact(&mut buf_a[..chunk])?;
        *read += chunk as u64;
        rb.read_exact(&mut buf_b[..chunk])?;
        *read += chunk as u64;
        if buf_a[..chunk] != buf_b[..chunk] {
            return Ok(false);
        }
        remaining -= chunk as u64;
    }
    Ok(true)
}
/// 仅请求属性、安全描述符与同步权限按相对父句柄打开文件（不跟随重解析点），
/// 专用于批量扫描阶段执行 `inspect_with_hardlinks`（含 ACL 与附加流检查），免去 `FILE_READ_DATA` 开销。
pub(crate) fn open_relative_for_inspect(parent: &File, s: &str) -> Result<File> {
    name(s)?;
    let mut buf: Vec<_> = s.encode_utf16().collect();
    let len = u16::try_from(buf.len() * 2).map_err(|_| unsafe_path("名称过长"))?;
    let mut us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(buf.as_mut_ptr()),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as _,
        RootDirectory: handle(parent),
        ObjectName: &mut us,
        Attributes: OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let opts = nt::FILE_OPEN_REPARSE_POINT | nt::FILE_SYNCHRONOUS_IO_NONALERT;
    let access = FILE_READ_ATTRIBUTES | READ_CONTROL | SYNCHRONIZE;
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    unsafe {
        let status = nt::NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            nt::FILE_OPEN,
            opts,
            None,
            0,
        );
        if status.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(status) as i32).into());
        }
        Ok(File::from_raw_handle(h.0))
    }
}
/// 仅请求属性与同步权限按相对父句柄打开文件或目录（不跟随重解析点），
/// 专用于来源稳定性指纹扫描等只读元数据场景，避免额外 `FILE_READ_DATA` 权限与共享开销。
pub(crate) fn open_relative_attrs(parent: &File, s: &str) -> Result<File> {
    name(s)?;
    let mut buf: Vec<_> = s.encode_utf16().collect();
    let len = u16::try_from(buf.len() * 2).map_err(|_| unsafe_path("名称过长"))?;
    let mut us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(buf.as_mut_ptr()),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as _,
        RootDirectory: handle(parent),
        ObjectName: &mut us,
        Attributes: OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let opts = nt::FILE_OPEN_REPARSE_POINT | nt::FILE_SYNCHRONOUS_IO_NONALERT;
    let access = FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    unsafe {
        let status = nt::NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            nt::FILE_OPEN,
            opts,
            None,
            0,
        );
        if status.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(status) as i32).into());
        }
        Ok(File::from_raw_handle(h.0))
    }
}
/// 仅用于同组目标硬链接重建后的只读身份/链接数验证（允许与已持有的主成员写/删句柄共存）。
pub(super) fn open_readonly_verify(parent: &File, s: &str) -> Result<File> {
    name(s)?;
    let mut buf: Vec<_> = s.encode_utf16().collect();
    let len = u16::try_from(buf.len() * 2).map_err(|_| unsafe_path("名称过长"))?;
    let mut us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(buf.as_mut_ptr()),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as _,
        RootDirectory: handle(parent),
        ObjectName: &mut us,
        Attributes: OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let opts = nt::FILE_OPEN_REPARSE_POINT | nt::FILE_SYNCHRONOUS_IO_NONALERT;
    let access = FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    unsafe {
        let status = nt::NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            nt::FILE_OPEN,
            opts,
            None,
            0,
        );
        if status.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(status) as i32).into());
        }
        Ok(File::from_raw_handle(h.0))
    }
}
pub(crate) fn open_lock_file(parent: &File, s: &str, writable: bool) -> Result<File> {
    name(s)?;
    let mut buf: Vec<_> = s.encode_utf16().collect();
    let len = u16::try_from(buf.len() * 2).map_err(|_| unsafe_path("名称过长"))?;
    let mut us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(buf.as_mut_ptr()),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as _,
        RootDirectory: handle(parent),
        ObjectName: &mut us,
        Attributes: OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let opts = nt::FILE_OPEN_REPARSE_POINT
        | nt::FILE_SYNCHRONOUS_IO_NONALERT
        | nt::FILE_NON_DIRECTORY_FILE;
    let access = if writable {
        FILE_READ_ATTRIBUTES | FILE_READ_DATA | FILE_WRITE_DATA | DELETE | SYNCHRONIZE
    } else {
        FILE_READ_ATTRIBUTES | FILE_READ_DATA | SYNCHRONIZE
    };
    let disposition = if writable {
        nt::FILE_OPEN_IF
    } else {
        nt::FILE_OPEN
    };
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let file = unsafe {
        let status = nt::NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            opts,
            None,
            0,
        );
        if status.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(status) as i32).into());
        }
        File::from_raw_handle(h.0)
    };
    reject_link(&file)?;
    Ok(file)
}
pub(crate) fn try_lock_file(f: &File, exclusive: bool) -> Result<bool> {
    use windows::Win32::System::IO::OVERLAPPED;
    let mut flags = LOCKFILE_FAIL_IMMEDIATELY;
    if exclusive {
        flags |= LOCKFILE_EXCLUSIVE_LOCK;
    }
    let mut ov = OVERLAPPED::default();
    match unsafe { LockFileEx(handle(f), flags, Some(0), 1, 0, &mut ov) } {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERROR_LOCK_VIOLATION.to_hresult() => Ok(false),
        Err(e) => Err(e.into()),
    }
}
/// 扫描只打开已有条目，允许构建进程写入。哈希后由调用方复核文件状态。
pub(crate) fn open_scan_entry(parent: &File, s: &str) -> Result<File> {
    open_relative(parent, s, None, false, FILE_GENERIC_READ)
}

/// 只打开已有目标，禁止写入者和删除者，不创建、不截断、不跟随重解析点。
pub(crate) fn open_dedup_target(parent: &File, s: &str) -> Result<File> {
    open_relative(parent, s, None, true, FILE_WRITE_DATA)
}

fn open_relative(
    parent: &File,
    s: &str,
    create_dir: Option<bool>,
    read: bool,
    extra_access: FILE_ACCESS_RIGHTS,
) -> Result<File> {
    name(s)?;
    let mut buf: Vec<_> = s.encode_utf16().collect();
    let len = u16::try_from(buf.len() * 2).map_err(|_| unsafe_path("名称过长"))?;
    let mut us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(buf.as_mut_ptr()),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as _,
        RootDirectory: handle(parent),
        ObjectName: &mut us,
        Attributes: OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let mut opts = nt::FILE_OPEN_REPARSE_POINT | nt::FILE_SYNCHRONOUS_IO_NONALERT;
    let mut access = FILE_READ_ATTRIBUTES | FILE_READ_DATA | SYNCHRONIZE;
    access |= extra_access;
    if read {
        access |= FILE_GENERIC_READ;
    }
    let disposition = if let Some(dir) = create_dir {
        opts |= if dir {
            nt::FILE_DIRECTORY_FILE
        } else {
            nt::FILE_NON_DIRECTORY_FILE
        };
        access |= FILE_GENERIC_WRITE | DELETE | FILE_GENERIC_READ;
        nt::FILE_CREATE
    } else {
        nt::FILE_OPEN
    };
    let share = match create_dir {
        Some(true) => FILE_SHARE_READ | FILE_SHARE_WRITE,
        Some(false) => FILE_SHARE_READ,
        None if read => FILE_SHARE_READ,
        None => FILE_SHARE_READ | FILE_SHARE_WRITE,
    };
    unsafe {
        let status = nt::NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            disposition,
            opts,
            None,
            0,
        );
        if status.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(status) as i32).into());
        }
        Ok(File::from_raw_handle(h.0))
    }
}
pub fn absent(parent: &File, n: &str) -> Result<()> {
    match child(parent, n, None, false) {
        Err(e) if e.os_code == Some(2) => Ok(()),
        Ok(_) => Err(Error::new("TARGET_EXISTS", "probe", "目标名称已被占用").at(n)),
        Err(e) => Err(e.at(n)),
    }
}
pub(crate) struct Chain {
    pub nodes: Vec<File>,
    pub ids: Vec<Id>,
}
impl Chain {
    pub fn last(&self) -> &File {
        self.nodes.last().unwrap()
    }
    pub fn open(p: &Path) -> Result<Self> {
        Self::walk(p, Some(crate::verified_root))
    }
    pub fn plain(p: &Path) -> Result<Self> {
        Self::walk(p, None)
    }
    fn walk(p: &Path, resolver: Option<fn(&Path, &File) -> Result<File>>) -> Result<Self> {
        let mut parts = p.components();
        let drive = parts
            .next()
            .ok_or_else(|| unsafe_path("无盘符"))?
            .as_os_str();
        let root = format!("{}\\", drive.to_string_lossy());
        if unsafe { GetDriveTypeW(&HSTRING::from(&root)) } != 3 {
            return Err(unsafe_path("仅允许本地固定卷"));
        }
        let f = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES.0)
            .share_mode(3)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&root)?;
        reject_link(&f)?;
        if final_path(&f)?
            .split_once("}\\")
            .is_none_or(|(_, relative)| !relative.is_empty())
        {
            return Err(unsafe_path("盘符指向子目录，无法确认完整祖先链"));
        }
        let mut chain = Self {
            ids: vec![id(&f)?],
            nodes: vec![f],
        };
        let mut path = PathBuf::from(root);
        for part in parts.skip(1) {
            let n = part
                .as_os_str()
                .to_str()
                .ok_or_else(|| unsafe_path("名称编码无效"))?;
            path.push(n);
            let f = child(chain.last(), n, None, false).map_err(|e| e.at(&path))?;
            if let Some(resolve) = resolver
                && n.eq_ignore_ascii_case(crate::MOUNT_NAME)
            {
                let root = resolve(&path, &f)?;
                chain.ids.push(id(&f)?);
                chain.nodes.push(f);
                chain.ids.push(id(&root)?);
                chain.nodes.push(root);
                continue;
            }
            reject_link(&f).map_err(|e| e.at(&path))?;
            if resolver.is_some()
                && n.contains('~')
                && Path::new(&final_path(&f)?)
                    .file_name()
                    .is_some_and(|v| v.eq_ignore_ascii_case(crate::MOUNT_NAME))
            {
                return Err(unsafe_path("拒绝挂载入口别名"));
            }
            chain.ids.push(id(&f)?);
            chain.nodes.push(f);
        }
        Ok(chain)
    }
}
pub fn final_path(f: &File) -> Result<String> {
    let mut stack = [0u16; 512];
    let len =
        unsafe { GetFinalPathNameByHandleW(handle(f), &mut stack, VOLUME_NAME_GUID) } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error().into());
    }
    if len < stack.len() {
        return String::from_utf16(&stack[..len]).map_err(|_| unsafe_path("无法无损表示路径"));
    }
    if len >= 32768 {
        return Err(unsafe_path("路径过长"));
    }
    let mut buf = vec![0u16; len + 1];
    let len2 = unsafe { GetFinalPathNameByHandleW(handle(f), &mut buf, VOLUME_NAME_GUID) } as usize;
    if len2 == 0 {
        return Err(io::Error::last_os_error().into());
    }
    if len2 >= buf.len() {
        return Err(unsafe_path("路径过长"));
    }
    String::from_utf16(&buf[..len2]).map_err(|_| unsafe_path("无法无损表示路径"))
}
pub(crate) fn capabilities(f: &File) -> Result<Capabilities> {
    describe(&volume_guid_of(f)?)
}

pub(crate) fn volume_guid_of(f: &File) -> Result<String> {
    let path = final_path(f)?;
    let guid = path
        .split_once("}\\")
        .ok_or_else(|| unsafe_path("无法解析卷 GUID"))?
        .0
        .to_owned()
        + "}\\";
    Ok(guid)
}
pub(crate) fn describe(guid: &str) -> Result<Capabilities> {
    let root = HSTRING::from(guid);
    let mut fs = [0u16; 64];
    let (mut flags, mut sectors, mut bytes, mut free) = (0, 0, 0, 0);
    unsafe {
        GetVolumeInformationW(&root, None, None, None, Some(&mut flags), Some(&mut fs))?;
        GetDiskFreeSpaceW(&root, Some(&mut sectors), Some(&mut bytes), None, None)?;
        let free_bytes = GetDiskFreeSpaceExW(&root, Some(&mut free), None, None)
            .ok()
            .map(|_| free);
        let file_system =
            String::from_utf16_lossy(fs.split(|x| *x == 0).next().unwrap_or_default());
        let cluster_bytes = u64::from(sectors) * u64::from(bytes);
        if cluster_bytes == 0 || !cluster_bytes.is_power_of_two() || cluster_bytes > 1 << 30 {
            return Err(unsafe_path("簇大小异常"));
        }
        Ok(Capabilities {
            volume: guid.into(),
            block_refcounting: flags & 0x08000000 != 0,
            file_system,
            cluster_bytes,
            free_bytes,
        })
    }
}
fn unsupported(msg: &str) -> Error {
    Error::new("UNSUPPORTED_FILE", "scan", msg)
}
pub(crate) fn verify_inherited_acl(f: &File) -> Result<()> {
    inherited_acl(f)
}
pub(crate) fn verify_no_extra_streams(f: &File, dir: bool) -> Result<()> {
    check_no_extra_streams(f, dir)
}
fn inherited_acl(f: &File) -> Result<()> {
    unsafe {
        let mut acl = std::ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            handle(f),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut acl),
            None,
            Some(&mut sd),
        )
        .ok()?;
        let check = (|| {
            let mut flags = 0;
            GetSecurityDescriptorControl(sd, &mut flags, &mut 0)?;
            if flags & 0x1000 != 0 || acl.is_null() || (*acl).AceCount == 0 {
                return Err(unsupported("不支持自定义访问控制"));
            }
            for i in 0..(*acl).AceCount {
                let mut ace = std::ptr::null_mut();
                GetAce(acl, i.into(), &mut ace)?;
                if (*ace.cast::<ACE_HEADER>()).AceFlags & 0x10 == 0 {
                    return Err(unsupported("存在显式访问控制项"));
                }
            }
            Ok(())
        })();
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        check
    }
}
fn check_no_extra_streams(f: &File, dir: bool) -> Result<()> {
    let mut buf = [0u64; 128];
    let streams = unsafe {
        GetFileInformationByHandleEx(
            handle(f),
            FileStreamInfo,
            buf.as_mut_ptr().cast(),
            size_of_val(&buf) as _,
        )
    };
    match streams {
        Ok(()) => {
            let v = unsafe { &*buf.as_ptr().cast::<FILE_STREAM_INFO>() };
            let start = offset_of!(FILE_STREAM_INFO, StreamName);
            if v.NextEntryOffset != 0
                || v.StreamNameLength != 14
                || unsafe {
                    std::slice::from_raw_parts(
                        buf.as_ptr().cast::<u8>().add(start).cast::<u16>(),
                        7,
                    )
                }
                .iter()
                .copied()
                .ne("::$DATA".encode_utf16())
            {
                return Err(unsupported("存在附加数据流"));
            }
        }
        Err(e) if dir && e.code() == ERROR_HANDLE_EOF.to_hresult() => (),
        Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {
            return Err(unsupported("存在附加数据流"));
        }
        Err(e) => return Err(e.into()),
    }
    Ok(())
}
pub(super) fn verify_link_count(f: &File, expected: u32) -> Result<()> {
    let st: FILE_STANDARD_INFO = info(f, FileStandardInfo)?;
    if !st.Directory && st.NumberOfLinks != expected {
        return Err(unsafe_path(&format!(
            "目标文件硬链接数不符（期望 {expected}，实际 {}）",
            st.NumberOfLinks
        )));
    }
    Ok(())
}
pub(super) fn inspect(f: &File) -> Result<super::Meta> {
    inspect_with_hardlinks(f, false)
}
pub(crate) fn inspect_with_hardlinks(f: &File, allow_multi_hardlinks: bool) -> Result<super::Meta> {
    let meta = inspect_meta_fast(f, allow_multi_hardlinks)?;
    inherited_acl(f)?;
    check_no_extra_streams(f, meta.dir)?;
    Ok(meta)
}
/// 轻量元数据校验（仅查 `FileBasicInfo` + `FileStandardInfo` + `FileIdInfo`，不含 ACL 与附加流检查）。
/// 适用于在扫描阶段已通过完整 `inspect_with_hardlinks` 校验后的变更复核：任何 ACL、附加流或内容修改均会推进 `ChangeTime`。
/// 单次查询扫描所需的全部内核基础元数据（1 次 Basic + 1 次 Standard + 1 次 FileId）。
pub(crate) struct ScanMeta {
    pub(crate) id: Id,
    pub(crate) dir: bool,
    pub(crate) len: u64,
    pub(crate) allocated: u64,
    pub(crate) attrs: u32,
    pub(crate) created: i64,
    pub(crate) mtime: i64,
    pub(crate) change: i64,
    pub(crate) nlinks: u32,
}

impl ScanMeta {
    pub(crate) fn is_reparse_point(&self) -> bool {
        self.attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
}

pub(crate) fn inspect_scan_meta(f: &File) -> Result<ScanMeta> {
    let b = basic(f)?;
    let st: FILE_STANDARD_INFO = info(f, FileStandardInfo)?;
    let fid = id(f)?;
    let dir = st.Directory;
    let len = if dir {
        0
    } else {
        st.EndOfFile
            .try_into()
            .map_err(|_| unsafe_path("长度异常"))?
    };
    let allocated = if dir {
        0
    } else {
        u64::try_from(st.AllocationSize).unwrap_or(0)
    };
    Ok(ScanMeta {
        id: fid,
        dir,
        len,
        allocated,
        attrs: b.FileAttributes,
        created: b.CreationTime,
        mtime: b.LastWriteTime,
        change: b.ChangeTime,
        nlinks: if dir { 1 } else { st.NumberOfLinks },
    })
}

pub(crate) fn inspect_meta_fast(f: &File, allow_multi_hardlinks: bool) -> Result<super::Meta> {
    let b = basic(f)?;
    if b.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(unsafe_path("拒绝重解析点"));
    }
    let st: FILE_STANDARD_INFO = info(f, FileStandardInfo)?;
    let dir = st.Directory;
    if !dir {
        if st.NumberOfLinks == 0 {
            return Err(unsupported("文件链接数异常"));
        }
        if st.NumberOfLinks != 1 && !allow_multi_hardlinks {
            return Err(unsupported("不支持多硬链接"));
        }
    }
    let allowed = 0x01
        | 0x02
        | 0x04
        | 0x10
        | 0x20
        | 0x80
        | 0x2000
        | if dir { 0 } else { FILE_ATTRIBUTE_SPARSE_FILE.0 };
    if b.FileAttributes & !allowed != 0 {
        return Err(unsupported(&format!(
            "不支持的属性 0x{:x}，包括压缩、加密或完整性设置",
            b.FileAttributes
        )));
    }
    Ok(super::Meta {
        id: id(f)?,
        dir,
        len: if dir {
            0
        } else {
            st.EndOfFile
                .try_into()
                .map_err(|_| unsafe_path("长度异常"))?
        },
        attrs: b.FileAttributes,
        mtime: b.LastWriteTime,
        change: b.ChangeTime,
        nlinks: if dir { 1 } else { st.NumberOfLinks },
    })
}
pub(super) fn inspect_junction(f: &File) -> Result<super::Meta> {
    let b = basic(f)?;
    let st: FILE_STANDARD_INFO = info(f, FileStandardInfo)?;
    if b.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 || !st.Directory {
        return Err(unsupported("不支持非目录重解析点"));
    }
    let allowed = 0x01 | 0x02 | 0x04 | 0x10 | 0x20 | 0x80 | 0x2000 | FILE_ATTRIBUTE_REPARSE_POINT.0;
    if b.FileAttributes & !allowed != 0 {
        return Err(unsupported(&format!(
            "不支持的属性 0x{:x}，包括压缩、加密或完整性设置",
            b.FileAttributes
        )));
    }
    inherited_acl(f)?;
    check_no_extra_streams(f, true)?;
    Ok(super::Meta {
        id: id(f)?,
        dir: true,
        len: 0,
        attrs: b.FileAttributes,
        mtime: b.LastWriteTime,
        change: b.ChangeTime,
        nlinks: 1,
    })
}
pub fn names(f: &File, cancel: &super::CancelToken) -> Result<Vec<String>> {
    let mut buf = vec![0u64; 8192];
    let entries = dir_entries_with_attrs(f, &mut buf, cancel)?;
    Ok(entries.into_iter().map(|(n, _)| n).collect())
}
/// 复用调用方缓冲区枚举目录子项，同时返回内核已在 `FILE_ID_BOTH_DIR_INFO` 中提供的 `FileAttributes`，
/// 避免每层目录重复堆分配 64 KiB 缓冲。
pub(crate) fn dir_entries_with_attrs(
    f: &File,
    buf: &mut [u64],
    cancel: &super::CancelToken,
) -> Result<Vec<(String, u32)>> {
    dir_entries_checked(f, buf, cancel, |_| Ok(()))
}

pub(crate) fn dir_entries_checked(
    f: &File,
    buf: &mut [u64],
    cancel: &super::CancelToken,
    mut reserve: impl FnMut(&str) -> Result<()>,
) -> Result<Vec<(String, u32)>> {
    let mut entries = vec![];
    let mut first = true;
    loop {
        cancel.check()?;
        let class = if first {
            first = false;
            FileIdBothDirectoryRestartInfo
        } else {
            FileIdBothDirectoryInfo
        };
        match unsafe {
            GetFileInformationByHandleEx(
                handle(f),
                class,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as _,
            )
        } {
            Err(e) if e.code() == ERROR_NO_MORE_FILES.to_hresult() => return Ok(entries),
            Err(e) => return Err(e.into()),
            Ok(()) => (),
        }
        let mut off = 0;
        loop {
            let bytes = buf.len() * 8;
            if off + size_of::<FILE_ID_BOTH_DIR_INFO>() > bytes || off % 8 != 0 {
                return Err(unsafe_path("目录项越界"));
            }
            let entry = unsafe { &*buf.as_ptr().add(off / 8).cast::<FILE_ID_BOTH_DIR_INFO>() };
            let start = off + offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
            let len = entry.FileNameLength as usize;
            if start + len > bytes || !len.is_multiple_of(2) {
                return Err(unsafe_path("目录名称越界"));
            }
            let raw = unsafe {
                std::slice::from_raw_parts(buf.as_ptr().cast::<u16>().add(start / 2), len / 2)
            };
            let n = String::from_utf16(raw).map_err(|_| unsafe_path("名称编码无效"))?;
            if n != "." && n != ".." {
                name(&n)?;
                reserve(&n)?;
                entries.push((n, entry.FileAttributes));
            }
            if entry.NextEntryOffset == 0 {
                break;
            }
            off += entry.NextEntryOffset as usize;
        }
    }
}
/// 专用于基于已验证父句柄的安全删除打开：
/// - 始终带 `FILE_OPEN_REPARSE_POINT` 且按父句柄相对解析（严禁路径逃逸或跟随外部重解析点）
/// - 对非目录叶项仅请求 `DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE`（免除多余 `FILE_READ_DATA` 检查）
fn open_for_delete(parent: &File, s: &str, need_list: bool) -> Result<File> {
    name(s)?;
    let mut buf: Vec<_> = s.encode_utf16().collect();
    let len = u16::try_from(buf.len() * 2).map_err(|_| unsafe_path("名称过长"))?;
    let mut us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(buf.as_mut_ptr()),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as _,
        RootDirectory: handle(parent),
        ObjectName: &mut us,
        Attributes: OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let opts = nt::FILE_OPEN_REPARSE_POINT | nt::FILE_SYNCHRONOUS_IO_NONALERT;
    let mut access = DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
    if need_list {
        access |= FILE_READ_DATA;
    }
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
    unsafe {
        let status = nt::NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            nt::FILE_OPEN,
            opts,
            None,
            0,
        );
        if status.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(status) as i32).into());
        }
        Ok(File::from_raw_handle(h.0))
    }
}
pub fn remove(f: &File) -> Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0
                | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE.0
                | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0,
        ),
    };
    unsafe {
        SetFileInformationByHandle(
            handle(f),
            FileDispositionInfoEx,
            (&info as *const FILE_DISPOSITION_INFO_EX).cast(),
            size_of_val(&info) as _,
        )?
    }
    Ok(())
}
/// 删除已打开句柄；优先走 `FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE` 一步完成，
/// 仅在罕见权限拒绝且带有只读属性时按需清除该单文件的只读属性并重试。
fn remove_entry_handle(parent: &File, entry: &str, item: File, attrs: u32) -> Result<()> {
    match remove(&item) {
        Ok(()) => Ok(()),
        Err(e)
            if e.os_code == Some(5)
                && (attrs & FILE_ATTRIBUTE_READONLY.0 != 0)
                && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0) =>
        {
            drop(item);
            let attr_h = open_for_attributes(parent, entry)?;
            if !is_link(&attr_h)? {
                set_file_readonly_handle(&attr_h, false)?;
            }
            drop(attr_h);
            let retry = open_for_delete(parent, entry, false)?;
            remove(&retry)
        }
        Err(e) => Err(e),
    }
}
// 按父句柄逐级安全清空目录内容。遇到重解析点只删除链接项本身，绝不进入目标。
// 对多子目录或大量叶文件启用有界并发工作线程，所有句柄均严格锚定于已验证父句柄。
pub(crate) fn clear_dir_verified(
    dir: &File,
    expected: &Id,
    keep_name: Option<&str>,
    cancel: &super::CancelToken,
) -> Result<()> {
    cancel.check()?;
    let b = basic(dir)?;
    if b.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(unsafe_path("拒绝重解析点"));
    }
    if id(dir)? != *expected {
        return Err(unsafe_path("目录身份已改变，停止清理"));
    }
    if b.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return Err(unsafe_path("目标不是目录"));
    }
    clear_dir_root_parallel(dir, keep_name, cancel)
}

fn clear_dir_root_parallel(
    dir: &File,
    keep_name: Option<&str>,
    cancel: &super::CancelToken,
) -> Result<()> {
    let max_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8);
    let mut root_buf = vec![0u64; 8192];
    clear_dir_budgeted(dir, keep_name, max_workers, &mut root_buf, cancel)
}

fn run_parallel_entries(
    dir: &File,
    items: &[(String, u32)],
    workers: usize,
    child_budget: usize,
    cancel: &super::CancelToken,
) -> Result<()> {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let first_err: Mutex<Option<Error>> = Mutex::new(None);
    let spawn_count = items.len().min(workers);

    std::thread::scope(|scope| {
        let mut joins = Vec::with_capacity(spawn_count);
        for _ in 0..spawn_count {
            if let Ok(j) = std::thread::Builder::new().spawn_scoped(scope, || {
                let mut local_buf = vec![0u64; 8192];
                while !stop.load(Ordering::Acquire) {
                    if let Err(e) = cancel.check() {
                        stop.store(true, Ordering::Release);
                        first_err.lock().unwrap().get_or_insert(e);
                        break;
                    }
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    let Some((entry, hint_attrs)) = items.get(idx) else {
                        break;
                    };
                    if let Err(e) = delete_single_child_verified_budgeted(
                        dir,
                        entry,
                        *hint_attrs,
                        child_budget,
                        &mut local_buf,
                        cancel,
                    ) {
                        stop.store(true, Ordering::Release);
                        first_err.lock().unwrap().get_or_insert(e);
                        break;
                    }
                }
            }) {
                joins.push(j);
            }
        }
        for j in joins {
            if j.join().is_err() {
                stop.store(true, Ordering::Release);
                first_err.lock().unwrap().get_or_insert(Error::new(
                    "INTERNAL_ERROR",
                    "cleanup",
                    "并发清理目录线程异常",
                ));
            }
        }
    });

    if let Some(e) = first_err.into_inner().unwrap() {
        return Err(e);
    }
    cancel.check()?;
    Ok(())
}

fn delete_single_child_verified_budgeted(
    parent: &File,
    entry: &str,
    hint_attrs: u32,
    budget: usize,
    buf: &mut Vec<u64>,
    cancel: &super::CancelToken,
) -> Result<()> {
    cancel.check()?;
    let hint_is_plain_dir = (hint_attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0)
        && (hint_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0);
    let item = match open_for_delete(parent, entry, hint_is_plain_dir) {
        Ok(f) => f,
        Err(e) if matches!(e.os_code, Some(2 | 3)) => return Ok(()),
        Err(e) => return Err(e),
    };
    let actual_attrs = basic(&item)?.FileAttributes;
    let is_reparse = actual_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0;
    let is_dir = actual_attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    if !is_reparse && is_dir {
        let dir_item = if hint_is_plain_dir {
            item
        } else {
            drop(item);
            match open_for_delete(parent, entry, true) {
                Ok(f) => f,
                Err(e) if matches!(e.os_code, Some(2 | 3)) => return Ok(()),
                Err(e) => return Err(e),
            }
        };
        let re_attrs = basic(&dir_item)?.FileAttributes;
        if re_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
            && re_attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0
        {
            clear_dir_budgeted(&dir_item, None, budget, buf, cancel)?;
        }
        return remove_entry_handle(parent, entry, dir_item, re_attrs);
    }
    remove_entry_handle(parent, entry, item, actual_attrs)
}

fn clear_dir_budgeted(
    dir: &File,
    keep_name: Option<&str>,
    budget: usize,
    buf: &mut Vec<u64>,
    cancel: &super::CancelToken,
) -> Result<()> {
    let entries = dir_entries_with_attrs(dir, buf, cancel)?;
    if entries.is_empty() {
        return Ok(());
    }
    if budget <= 1 {
        for (entry, hint_attrs) in entries {
            if keep_name.is_some_and(|k| entry.eq_ignore_ascii_case(k)) {
                continue;
            }
            delete_single_child_verified_budgeted(dir, &entry, hint_attrs, 1, buf, cancel)?;
        }
        return Ok(());
    }

    let mut leaves = Vec::new();
    let mut subdirs = Vec::new();
    for (entry, hint_attrs) in entries {
        if keep_name.is_some_and(|k| entry.eq_ignore_ascii_case(k)) {
            continue;
        }
        let is_plain_dir = (hint_attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0)
            && (hint_attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0);
        if is_plain_dir {
            subdirs.push((entry, hint_attrs));
        } else {
            leaves.push((entry, hint_attrs));
        }
    }

    if leaves.len() >= 32 {
        run_parallel_entries(dir, &leaves, budget, 1, cancel)?;
    } else {
        for (entry, hint_attrs) in leaves {
            delete_single_child_verified_budgeted(dir, &entry, hint_attrs, 1, buf, cancel)?;
        }
    }

    if subdirs.len() >= 2 {
        let sub_workers = subdirs.len().min(budget);
        let child_budget = (budget / sub_workers).max(1);
        run_parallel_entries(dir, &subdirs, sub_workers, child_budget, cancel)?;
    } else if let Some((entry, hint_attrs)) = subdirs.into_iter().next() {
        // 单链子目录（如 target -> debug -> deps）完整继承全部线程预算，避免并发退化
        delete_single_child_verified_budgeted(dir, &entry, hint_attrs, budget, buf, cancel)?;
    }
    Ok(())
}

pub(crate) fn remove_tree_verified(
    parent: &File,
    n: &str,
    expected: &Id,
    cancel: &super::CancelToken,
) -> Result<()> {
    cancel.check()?;
    let root = open_for_delete(parent, n, true)?;
    let attrs = basic(&root)?.FileAttributes;
    // 直接单遍清空：FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE 原生忽略只读属性，
    // 避免原先额外遍历整棵树清除只读属性带来的 2x 全树扫描与句柄开销。
    clear_dir_verified(&root, expected, None, cancel)?;
    remove_entry_handle(parent, n, root, attrs)
}

pub(super) fn open_for_attributes(parent: &File, s: &str) -> Result<File> {
    name(s)?;
    let mut buf: Vec<_> = s.encode_utf16().collect();
    let len = u16::try_from(buf.len() * 2).map_err(|_| unsafe_path("名称过长"))?;
    let mut us = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(buf.as_mut_ptr()),
    };
    let oa = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as _,
        RootDirectory: handle(parent),
        ObjectName: &mut us,
        Attributes: OBJECT_ATTRIBUTE_FLAGS(0x40),
        ..Default::default()
    };
    let mut h = HANDLE::default();
    let opts = nt::FILE_OPEN_REPARSE_POINT | nt::FILE_SYNCHRONOUS_IO_NONALERT;
    let access = FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | SYNCHRONIZE;
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    unsafe {
        let status = nt::NtCreateFile(
            &mut h,
            access,
            &oa,
            &mut IO_STATUS_BLOCK::default(),
            None,
            FILE_ATTRIBUTE_NORMAL,
            share,
            nt::FILE_OPEN,
            opts,
            None,
            0,
        );
        if status.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(status) as i32).into());
        }
        Ok(File::from_raw_handle(h.0))
    }
}

fn set_file_readonly_handle(f: &File, readonly: bool) -> Result<()> {
    let cur = basic(f)?;
    let base = cur.FileAttributes
        & !(FILE_ATTRIBUTE_DIRECTORY.0
            | FILE_ATTRIBUTE_SPARSE_FILE.0
            | FILE_ATTRIBUTE_REPARSE_POINT.0);
    let desired = if readonly {
        base | FILE_ATTRIBUTE_READONLY.0
    } else {
        base & !FILE_ATTRIBUTE_READONLY.0
    };
    let has_ro = cur.FileAttributes & FILE_ATTRIBUTE_READONLY.0 != 0;
    if has_ro == readonly {
        return Ok(());
    }
    let data = FILE_BASIC_INFO {
        FileAttributes: if desired == 0 {
            FILE_ATTRIBUTE_NORMAL.0
        } else {
            desired
        },
        ..Default::default()
    };
    unsafe {
        SetFileInformationByHandle(
            handle(f),
            FileBasicInfo,
            (&data as *const FILE_BASIC_INFO).cast(),
            size_of_val(&data) as _,
        )?
    }
    Ok(())
}

/// 在已验证目录身份的句柄树上设置或清除普通文件的 `FILE_ATTRIBUTE_READONLY`。
/// 遇到任何重解析点均直接跳过，绝不跟随链接；仅用于防止普通误写，不替代 OS 级权限隔离。
pub(crate) fn set_tree_readonly_verified(
    dir: &File,
    expected: &Id,
    readonly: bool,
    cancel: &super::CancelToken,
) -> Result<()> {
    cancel.check()?;
    reject_link(dir)?;
    if id(dir)? != *expected {
        return Err(unsafe_path("目录身份已改变，停止修改只读属性"));
    }
    if !dir.metadata()?.is_dir() {
        return Err(unsafe_path("目标不是目录"));
    }
    set_tree_readonly_inner(dir, readonly, cancel)
}

fn set_tree_readonly_inner(dir: &File, readonly: bool, cancel: &super::CancelToken) -> Result<()> {
    for entry in names(dir, cancel)? {
        cancel.check()?;
        let item = child(dir, &entry, None, false)?;
        if is_link(&item)? {
            continue;
        }
        let item_id = id(&item)?;
        if item.metadata()?.is_dir() {
            set_tree_readonly_inner(&item, readonly, cancel)?;
            if !readonly {
                let attr_handle = open_for_attributes(dir, &entry)?;
                if !is_link(&attr_handle)? && id(&attr_handle)? == item_id {
                    set_file_readonly_handle(&attr_handle, false)?;
                }
            }
        } else {
            let attr_handle = open_for_attributes(dir, &entry)?;
            reject_link(&attr_handle)?;
            if id(&attr_handle)? != item_id {
                return Err(unsafe_path("文件身份在修改只读属性期间发生变化").at(&entry));
            }
            set_file_readonly_handle(&attr_handle, readonly)?;
        }
    }
    Ok(())
}

/// 树内容完整性摘要（流式 SHA-256，不将整文件读入内存）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TreeContentDigest {
    pub digest: String,
    pub file_count: u64,
    pub logical_bytes: u64,
}

fn relative_target_within(target_final: &str, bound_final: &str) -> Option<String> {
    let t_norm = target_final.trim_end_matches('\\');
    let b_norm = bound_final.trim_end_matches('\\');
    let t_parts: Vec<&str> = t_norm.split('\\').collect();
    let b_parts: Vec<&str> = b_norm.split('\\').collect();
    if t_parts.len() < b_parts.len() {
        return None;
    }
    for (tp, bp) in t_parts.iter().zip(&b_parts) {
        if !tp.eq_ignore_ascii_case(bp) {
            return None;
        }
    }
    Some(
        t_parts[b_parts.len()..]
            .iter()
            .filter(|p| !p.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// 基于安全目录句柄递归计算确定性树内容 SHA-256 摘要（含相对路径、条目类型、长度、稀疏属性、
/// 允许的内部 Junction 目标及所有普通文件实际内容字节的流式 SHA-256）。
#[cfg(test)]
fn hash_tree_contents_verified(
    dir: &File,
    expected: &Id,
    junction_boundary_final: Option<&str>,
    allow_internal_junctions: bool,
    cancel: &super::CancelToken,
) -> Result<TreeContentDigest> {
    hash_tree_contents_with_hardlinks(
        dir,
        expected,
        junction_boundary_final,
        allow_internal_junctions,
        false,
        cancel,
    )
}

/// 收集已验证身份的目录树中所有原本带有 `FILE_ATTRIBUTE_READONLY` 属性的普通文件相对路径（`/` 分隔）。
/// 遇到任何重解析点直接跳过，绝不跟随链接。
pub(crate) fn collect_readonly_paths(
    root: &File,
    expected: &Id,
    cancel: &super::CancelToken,
) -> Result<Vec<String>> {
    cancel.check()?;
    reject_link(root)?;
    if id(root)? != *expected {
        return Err(unsafe_path("目录身份已改变，停止收集只读属性"));
    }
    if !root.metadata()?.is_dir() {
        return Err(unsafe_path("目标不是目录"));
    }
    let mut out = Vec::new();
    let mut stack: Vec<(String, Option<File>)> = vec![(String::new(), None)];
    while let Some((prefix, owned)) = stack.pop() {
        cancel.check()?;
        let cur = owned.as_ref().unwrap_or(root);
        for entry in names(cur, cancel)? {
            cancel.check()?;
            let rel = if prefix.is_empty() {
                entry.clone()
            } else {
                format!("{prefix}/{entry}")
            };
            let item = child(cur, &entry, None, false).map_err(|e| e.at(&rel))?;
            if is_link(&item).map_err(|e| e.at(&rel))? {
                continue;
            }
            let b = basic(&item).map_err(|e| e.at(&rel))?;
            if b.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
                stack.push((rel, Some(item)));
            } else if b.FileAttributes & FILE_ATTRIBUTE_READONLY.0 != 0 {
                out.push(rel);
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// 在已验证身份的目录树上恢复原始只读属性：
/// 先确保非目标文件清除保护性只读位，再对 `readonly_paths` 中记录的相对路径设置只读位。
/// 遇到任何重解析点直接跳过，绝不跟随链接。
pub(crate) fn restore_readonly_flags(
    root: &File,
    expected: &Id,
    readonly_paths: &std::collections::BTreeSet<String>,
    cancel: &super::CancelToken,
) -> Result<()> {
    cancel.check()?;
    reject_link(root)?;
    if id(root)? != *expected {
        return Err(unsafe_path("目录身份已改变，停止恢复只读属性"));
    }
    if !root.metadata()?.is_dir() {
        return Err(unsafe_path("目标不是目录"));
    }
    let lower_set: std::collections::HashSet<String> = readonly_paths
        .iter()
        .map(|p| p.replace('\\', "/").to_lowercase())
        .collect();
    restore_readonly_inner(root, "", &lower_set, cancel)
}

fn restore_readonly_inner(
    dir: &File,
    prefix: &str,
    readonly_lower: &std::collections::HashSet<String>,
    cancel: &super::CancelToken,
) -> Result<()> {
    for entry in names(dir, cancel)? {
        cancel.check()?;
        let rel = if prefix.is_empty() {
            entry.clone()
        } else {
            format!("{prefix}/{entry}")
        };
        let item = child(dir, &entry, None, false).map_err(|e| e.at(&rel))?;
        if is_link(&item).map_err(|e| e.at(&rel))? {
            continue;
        }
        let item_id = id(&item).map_err(|e| e.at(&rel))?;
        if item.metadata()?.is_dir() {
            restore_readonly_inner(&item, &rel, readonly_lower, cancel)?;
            let attr_handle = open_for_attributes(dir, &entry).map_err(|e| e.at(&rel))?;
            if !is_link(&attr_handle)? && id(&attr_handle)? == item_id {
                set_file_readonly_handle(&attr_handle, false).map_err(|e| e.at(&rel))?;
            }
        } else {
            let want_ro = readonly_lower.contains(&rel.to_lowercase());
            let attr_handle = open_for_attributes(dir, &entry).map_err(|e| e.at(&rel))?;
            reject_link(&attr_handle).map_err(|e| e.at(&rel))?;
            if id(&attr_handle)? != item_id {
                return Err(unsafe_path("文件身份在恢复只读属性期间发生变化").at(&rel));
            }
            set_file_readonly_handle(&attr_handle, want_ro).map_err(|e| e.at(&rel))?;
        }
    }
    Ok(())
}

/// 支持可选闭合内部硬链接的确定性树内容流式 SHA-256 校验。
pub(crate) fn hash_tree_contents_with_hardlinks(
    dir: &File,
    expected: &Id,
    junction_boundary_final: Option<&str>,
    allow_internal_junctions: bool,
    allow_internal_hardlinks: bool,
    cancel: &super::CancelToken,
) -> Result<TreeContentDigest> {
    hash_tree_at_prefix(
        dir,
        expected,
        junction_boundary_final,
        allow_internal_junctions,
        allow_internal_hardlinks,
        cancel,
        "",
    )
}

/// 物化暂存目录时沿用清单中的相对前缀，避免移动前后同一棵树得到不同摘要。
pub(crate) fn hash_tree_at_prefix(
    dir: &File,
    expected: &Id,
    junction_boundary_final: Option<&str>,
    allow_internal_junctions: bool,
    allow_internal_hardlinks: bool,
    cancel: &super::CancelToken,
    prefix: &str,
) -> Result<TreeContentDigest> {
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;

    cancel.check()?;
    reject_link(dir)?;
    if id(dir)? != *expected {
        return Err(unsafe_path("目录身份与记录不符"));
    }
    if !dir.metadata()?.is_dir() {
        return Err(unsafe_path("目标不是目录"));
    }

    struct HlGroup {
        expected_nlinks: u32,
        len: u64,
        is_sparse: bool,
        content_hash: [u8; 32],
        paths: Vec<String>,
    }

    let mut entry_digests: Vec<[u8; 32]> = Vec::new();
    let mut hardlink_groups: HashMap<Id, HlGroup> = HashMap::new();
    let mut file_count = 0u64;
    let mut logical_bytes = 0u64;
    let mut buf = vec![0u8; 64 * 1024];

    // 先处理根目录自身的子项，再通过显式栈深度遍历子目录（克隆句柄无需额外路径解析）。
    let mut stack: Vec<(String, Option<File>)> = vec![(prefix.to_owned(), None)];
    while let Some((rel_prefix, owned_dir)) = stack.pop() {
        cancel.check()?;
        let cur_dir = owned_dir.as_ref().unwrap_or(dir);
        if !rel_prefix.is_empty() {
            let mut h = Sha256::new();
            h.update(b"dir\0");
            h.update(rel_prefix.as_bytes());
            entry_digests.push(h.finalize().into());
        }
        let mut children = names(cur_dir, cancel)?;
        children.sort_by(|a, b| {
            a.to_lowercase()
                .cmp(&b.to_lowercase())
                .then_with(|| a.cmp(b))
        });
        let mut seen = std::collections::HashSet::with_capacity(children.len());
        for entry in children {
            cancel.check()?;
            let rel = if rel_prefix.is_empty() {
                entry.clone()
            } else {
                format!("{rel_prefix}/{entry}")
            };
            if !seen.insert(entry.to_lowercase()) {
                return Err(unsafe_path("目录中存在大小写冲突项").at(&rel));
            }
            let mut item = child(cur_dir, &entry, None, true).map_err(|e| e.at(&rel))?;
            if is_link(&item).map_err(|e| e.at(&rel))? {
                if !allow_internal_junctions {
                    return Err(unsafe_path("受检目录包含非预期重解析点").at(&rel));
                }
                let Some(raw_target) = read_junction_target(&item).map_err(|e| e.at(&rel))? else {
                    return Err(unsafe_path("重解析点状态已变化").at(&rel));
                };
                let target_local = local(&raw_target).map_err(|e| e.at(&rel))?;
                let target_chain = Chain::open(&target_local).map_err(|e| e.at(&rel))?;
                if !target_chain.last().metadata()?.is_dir() {
                    return Err(unsafe_path("Junction 目标不是目录").at(&rel));
                }
                let target_final = final_path(target_chain.last()).map_err(|e| e.at(&rel))?;
                let Some(bound) = junction_boundary_final else {
                    return Err(unsafe_path("缺少 Junction 边界配置").at(&rel));
                };
                let Some(target_rel) = relative_target_within(&target_final, bound) else {
                    return Err(unsafe_path("Junction 目标超出允许边界").at(&rel));
                };
                let mut h = Sha256::new();
                h.update(b"junction\0");
                h.update(rel.as_bytes());
                h.update(b"\0");
                if !prefix.is_empty() {
                    h.update(prefix.as_bytes());
                    if !target_rel.is_empty() {
                        h.update(b"/");
                    }
                }
                h.update(target_rel.to_lowercase().as_bytes());
                entry_digests.push(h.finalize().into());
                continue;
            }
            let st: FILE_STANDARD_INFO = info(&item, FileStandardInfo).map_err(|e| e.at(&rel))?;
            if st.Directory {
                stack.push((rel, Some(item)));
                continue;
            }
            if st.NumberOfLinks == 0 {
                return Err(Error::new(
                    "UNSUPPORTED_FILE",
                    "verify",
                    "受检目录包含链接数异常的文件",
                )
                .at(&rel));
            }
            if st.NumberOfLinks != 1 && !allow_internal_hardlinks {
                return Err(
                    Error::new("UNSUPPORTED_FILE", "verify", "受检目录包含多硬链接文件").at(&rel),
                );
            }
            let b = basic(&item).map_err(|e| e.at(&rel))?;
            let is_sparse = b.FileAttributes & FILE_ATTRIBUTE_SPARSE_FILE.0 != 0;
            let len =
                u64::try_from(st.EndOfFile).map_err(|_| unsafe_path("文件长度异常").at(&rel))?;

            let content_hash: [u8; 32] = if st.NumberOfLinks > 1 {
                let fid = id(&item).map_err(|e| e.at(&rel))?;
                if let Some(group) = hardlink_groups.get_mut(&fid) {
                    if group.expected_nlinks != st.NumberOfLinks
                        || group.len != len
                        || group.is_sparse != is_sparse
                    {
                        return Err(Error::new(
                            "VALIDATION_FAILED",
                            "verify",
                            "硬链接组元数据在校验期间发生变化",
                        )
                        .at(&rel));
                    }
                    group.paths.push(rel.clone());
                    group.content_hash
                } else {
                    let hash = hash_single_file(&mut item, len, is_sparse, &mut buf, &rel, cancel)?;
                    hardlink_groups.insert(
                        fid,
                        HlGroup {
                            expected_nlinks: st.NumberOfLinks,
                            len,
                            is_sparse,
                            content_hash: hash,
                            paths: vec![rel.clone()],
                        },
                    );
                    hash
                }
            } else {
                hash_single_file(&mut item, len, is_sparse, &mut buf, &rel, cancel)?
            };

            let mut h = Sha256::new();
            h.update(b"file\0");
            h.update(rel.as_bytes());
            h.update(b"\0");
            h.update(len.to_le_bytes());
            h.update([u8::from(is_sparse)]);
            h.update(content_hash);
            entry_digests.push(h.finalize().into());

            file_count += 1;
            logical_bytes = logical_bytes.saturating_add(len);
        }
    }

    // 校验所有内部硬链接组必须完全闭合，并将硬链接组别名拓扑纳入完整性摘要。
    for (_, mut group) in hardlink_groups {
        let seen = group.paths.len();
        let expected_links = group.expected_nlinks as usize;
        if seen < expected_links {
            return Err(Error::new(
                "UNSUPPORTED_FILE",
                "verify",
                format!(
                    "受检目录包含未闭合的多硬链接文件（树内 {seen} 处，实际共 {expected_links} 个硬链接）"
                ),
            )
            .at(group.paths.first().map(String::as_str).unwrap_or("")));
        }
        if seen > expected_links {
            return Err(Error::new(
                "VALIDATION_FAILED",
                "verify",
                "受检目录硬链接数在校验期间发生变化",
            )
            .at(group.paths.first().map(String::as_str).unwrap_or("")));
        }
        group.paths.sort_unstable();
        let mut h = Sha256::new();
        h.update(b"hardlink-group\0");
        for p in &group.paths {
            h.update(p.as_bytes());
            h.update(b"\0");
        }
        entry_digests.push(h.finalize().into());
    }

    entry_digests.sort_unstable();
    let mut root_hasher = Sha256::new();
    root_hasher.update(b"yugfs-tree-content-v1\0");
    root_hasher.update(file_count.to_le_bytes());
    for d in entry_digests {
        root_hasher.update(d);
    }

    Ok(TreeContentDigest {
        digest: format!("{:x}", root_hasher.finalize()),
        file_count,
        logical_bytes,
    })
}

fn hash_single_file(
    item: &mut File,
    len: u64,
    is_sparse: bool,
    buf: &mut [u8],
    rel: &str,
    cancel: &super::CancelToken,
) -> Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    use std::io::{Read, Seek, SeekFrom};

    let mut file_hasher = Sha256::new();
    if is_sparse && len > 0 {
        let ranges = query_allocated_ranges(item, len).map_err(|e| e.at(rel))?;
        file_hasher.update(b"sparse:");
        file_hasher.update(len.to_le_bytes());
        for (off, rlen) in ranges {
            file_hasher.update(off.to_le_bytes());
            file_hasher.update(rlen.to_le_bytes());
            item.seek(SeekFrom::Start(off))
                .map_err(|e| Error::from(e).at(rel))?;
            let mut rem = rlen;
            while rem > 0 {
                cancel.check()?;
                let want = rem.min(buf.len() as u64) as usize;
                item.read_exact(&mut buf[..want])
                    .map_err(|e| Error::from(e).at(rel))?;
                file_hasher.update(&buf[..want]);
                rem -= want as u64;
            }
        }
    } else {
        let mut read_total = 0u64;
        loop {
            cancel.check()?;
            let n = item.read(buf).map_err(|e| Error::from(e).at(rel))?;
            if n == 0 {
                break;
            }
            file_hasher.update(&buf[..n]);
            read_total = read_total
                .checked_add(n as u64)
                .ok_or_else(|| unsafe_path("文件读取字节溢出").at(rel))?;
        }
        if read_total != len {
            return Err(Error::new(
                "VALIDATION_FAILED",
                "verify",
                "文件内容在哈希校验期间长度发生变化",
            )
            .at(rel));
        }
    }
    Ok(file_hasher.finalize().into())
}

/// 通过 `NtSetInformationFile(FileLinkInformation)` 在已验证的父目录句柄下为目标文件创建硬链接。
/// 绝不经由可被并发替换的绝对路径，且不允许覆盖已有目标。
pub(crate) fn create_hardlink_relative(src: &File, parent: &File, n: &str) -> Result<()> {
    name(n)?;
    let wide: Vec<u16> = n.encode_utf16().collect();
    // FILE_LINK_INFORMATION 与 FILE_RENAME_INFO 内存布局相同：
    // ReplaceIfExists (bool/padding) + RootDirectory (HANDLE) + FileNameLength (u32) + FileName ([u16; 1])
    let bytes = size_of::<FILE_RENAME_INFO>() + wide.len() * 2;
    let mut buf = vec![0u64; bytes.div_ceil(8)];
    unsafe {
        let ptr = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*ptr).Anonymous.ReplaceIfExists = false;
        (*ptr).RootDirectory = handle(parent);
        (*ptr).FileNameLength = (wide.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            buf.as_mut_ptr()
                .cast::<u8>()
                .add(offset_of!(FILE_RENAME_INFO, FileName))
                .cast(),
            wide.len(),
        );
        let rc = nt::NtSetInformationFile(
            handle(src),
            &mut IO_STATUS_BLOCK::default(),
            ptr.cast(),
            bytes as u32,
            nt::FileLinkInformation,
        );
        if rc.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(rc) as i32).into());
        }
    }
    Ok(())
}
pub fn publish(f: &File, parent: &File, n: &str) -> Result<()> {
    rename_relative(f, parent, n, false)
}
pub(crate) fn replace(f: &File, parent: &File, n: &str) -> Result<()> {
    rename_relative(f, parent, n, true)
}
fn rename_relative(f: &File, parent: &File, n: &str, overwrite: bool) -> Result<()> {
    name(n)?;
    let wide: Vec<_> = n.encode_utf16().collect();
    let bytes = size_of::<FILE_RENAME_INFO>() + wide.len() * 2;
    let mut buf = vec![0u64; bytes.div_ceil(8)];
    unsafe {
        let ptr = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        if overwrite {
            (*ptr).Anonymous.ReplaceIfExists = true;
        }
        (*ptr).RootDirectory = handle(parent);
        (*ptr).FileNameLength = (wide.len() * 2) as _;
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            buf.as_mut_ptr()
                .cast::<u8>()
                .add(offset_of!(FILE_RENAME_INFO, FileName))
                .cast(),
            wide.len(),
        );
        let rc = nt::NtSetInformationFile(
            handle(f),
            &mut IO_STATUS_BLOCK::default(),
            ptr.cast(),
            bytes as _,
            nt::FileRenameInformation,
        );
        if rc.is_err() {
            return Err(io::Error::from_raw_os_error(RtlNtStatusToDosError(rc) as _).into());
        }
    }
    Ok(())
}
pub(crate) fn finish(f: &File, m: &super::Meta) -> Result<()> {
    let _ = finish_returning_basic(f, m)?;
    Ok(())
}
pub(crate) fn finish_returning_basic(f: &File, m: &super::Meta) -> Result<FILE_BASIC_INFO> {
    let attrs = m.attrs
        & !(FILE_ATTRIBUTE_DIRECTORY.0
            | FILE_ATTRIBUTE_SPARSE_FILE.0
            | FILE_ATTRIBUTE_REPARSE_POINT.0);
    let data = FILE_BASIC_INFO {
        LastWriteTime: m.mtime,
        FileAttributes: if attrs == 0 {
            FILE_ATTRIBUTE_NORMAL.0
        } else {
            attrs
        },
        ..Default::default()
    };
    unsafe {
        SetFileInformationByHandle(
            handle(f),
            FileBasicInfo,
            (&data as *const FILE_BASIC_INFO).cast(),
            size_of_val(&data) as _,
        )?
    }
    let actual = basic(f)?;
    if actual.LastWriteTime != m.mtime
        || actual.FileAttributes != m.attrs
        || (!m.dir && u64::try_from(standard_info(f)?.EndOfFile).unwrap_or(u64::MAX) != m.len)
    {
        return Err(Error::new(
            "VALIDATION_FAILED",
            "validate",
            "目标长度、属性或修改时间不一致",
        ));
    }
    Ok(actual)
}
use windows::Win32::System::{IO::DeviceIoControl, Ioctl::*};
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
fn control<T>(f: &File, op: u32, v: &T) -> Result<()> {
    unsafe {
        DeviceIoControl(
            handle(f),
            op,
            Some((v as *const T).cast()),
            size_of::<T>() as _,
            None,
            0,
            Some(&mut 0),
            None,
        )?
    }
    Ok(())
}
pub fn sparse(f: &File, enable: bool) -> Result<()> {
    control(
        f,
        FSCTL_SET_SPARSE,
        &FILE_SET_SPARSE_BUFFER { SetSparse: enable },
    )
}
pub fn query_allocated_ranges(f: &File, len: u64) -> Result<Vec<(u64, u64)>> {
    query_allocated_ranges_with_cap(f, len, 64)
}
fn query_allocated_ranges_with_cap(
    f: &File,
    len: u64,
    batch_size: usize,
) -> Result<Vec<(u64, u64)>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    i64::try_from(len).map_err(|_| unsafe_path("长度异常"))?;
    let mut out = vec![FILE_ALLOCATED_RANGE_BUFFER::default(); batch_size.max(1)];
    let mut ranges = Vec::new();
    let mut start = 0u64;
    while start < len {
        let query = FILE_ALLOCATED_RANGE_BUFFER {
            FileOffset: start as i64,
            Length: (len - start) as i64,
        };
        let mut returned = 0u32;
        let res = unsafe {
            DeviceIoControl(
                handle(f),
                FSCTL_QUERY_ALLOCATED_RANGES,
                Some((&query as *const FILE_ALLOCATED_RANGE_BUFFER).cast()),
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
            Err(e) => return Err(e.into()),
        };
        let count = (returned as usize) / size_of::<FILE_ALLOCATED_RANGE_BUFFER>();
        if count == 0 {
            if more {
                return Err(Error::new("IO_ERROR", "transfer", "稀疏区间查询未前进"));
            }
            break;
        }
        for r in &out[..count] {
            let off = u64::try_from(r.FileOffset).map_err(|_| unsafe_path("稀疏区间偏移异常"))?;
            let rlen = u64::try_from(r.Length).map_err(|_| unsafe_path("稀疏区间长度异常"))?;
            if rlen == 0 {
                continue;
            }
            let end = off
                .checked_add(rlen)
                .ok_or_else(|| unsafe_path("稀疏区间溢出"))?
                .min(len);
            if end > off {
                ranges.push((off, end - off));
            }
        }
        if !more {
            break;
        }
        let last = &out[count - 1];
        let next = u64::try_from(last.FileOffset)
            .ok()
            .and_then(|o| {
                u64::try_from(last.Length)
                    .ok()
                    .and_then(|l| o.checked_add(l))
            })
            .ok_or_else(|| unsafe_path("稀疏区间溢出"))?;
        if next <= start {
            return Err(Error::new("IO_ERROR", "transfer", "稀疏区间查询未前进"));
        }
        start = next;
    }
    Ok(ranges)
}
pub(crate) fn clean_local_path_str(p: &Path) -> Result<String> {
    let raw = p
        .to_str()
        .ok_or_else(|| unsafe_path("路径编码无效"))?
        .replace('/', "\\");
    let stripped = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\??\"))
        .unwrap_or(&raw);
    let trimmed = if stripped.len() > 3 {
        stripped.trim_end_matches('\\')
    } else {
        stripped
    };
    let bytes = trimmed.as_bytes();
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return Err(unsafe_path("仅支持本地驱动器路径").at(p));
    }
    Ok(trimmed.to_owned())
}
fn parse_mount_point_reparse_buffer(buf: &[u8]) -> Result<PathBuf> {
    if buf.len() < 8 {
        return Err(unsafe_path("重解析数据不完整"));
    }
    let tag = u32::from_le_bytes(buf[0..4].try_into().unwrap());
    let data_len = u16::from_le_bytes(buf[4..6].try_into().unwrap()) as usize;
    if tag != IO_REPARSE_TAG_MOUNT_POINT {
        return Err(unsupported("不支持符号链接或未知重解析点"));
    }
    if data_len < 8 || 8 + data_len > buf.len() {
        return Err(unsafe_path("重解析数据长度无效"));
    }
    let sub_off = u16::from_le_bytes(buf[8..10].try_into().unwrap()) as usize;
    let sub_len = u16::from_le_bytes(buf[10..12].try_into().unwrap()) as usize;
    let path_buf = &buf[16..8 + data_len];
    if !sub_off.is_multiple_of(2)
        || !sub_len.is_multiple_of(2)
        || sub_len == 0
        || sub_off + sub_len > path_buf.len()
    {
        return Err(unsafe_path("重解析目标偏移或长度无效"));
    }
    let wide: Vec<u16> = path_buf[sub_off..sub_off + sub_len]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let raw = String::from_utf16(&wide).map_err(|_| unsafe_path("重解析目标编码无效"))?;
    let stripped = raw
        .strip_prefix(r"\??\")
        .ok_or_else(|| unsafe_path("重解析目标缺少本地前缀"))?;
    if stripped
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"Volume{"))
    {
        return Err(unsafe_path("不支持卷挂载点"));
    }
    let clean = clean_local_path_str(Path::new(stripped))?;
    Ok(PathBuf::from(clean))
}
pub fn read_junction_target(f: &File) -> Result<Option<PathBuf>> {
    let b = basic(f)?;
    if b.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0 {
        return Ok(None);
    }
    if b.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 == 0 {
        return Err(unsupported("不支持非目录重解析点"));
    }
    let mut buf = vec![0u64; MAXIMUM_REPARSE_DATA_BUFFER_SIZE / 8];
    let mut returned = 0u32;
    unsafe {
        DeviceIoControl(
            handle(f),
            FSCTL_GET_REPARSE_POINT,
            None,
            0,
            Some(buf.as_mut_ptr().cast()),
            MAXIMUM_REPARSE_DATA_BUFFER_SIZE as _,
            Some(&mut returned),
            None,
        )?;
    }
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), returned as usize) };
    parse_mount_point_reparse_buffer(bytes).map(Some)
}
pub fn create_junction(parent: &File, s: &str, target: &Path) -> Result<File> {
    let clean = clean_local_path_str(target)?;
    let sub = format!(r"\??\{clean}");
    let sub_u16: Vec<u16> = sub.encode_utf16().collect();
    let print_u16: Vec<u16> = clean.encode_utf16().collect();
    let sub_bytes = u16::try_from(sub_u16.len() * 2).map_err(|_| unsafe_path("目标路径过长"))?;
    let print_bytes =
        u16::try_from(print_u16.len() * 2).map_err(|_| unsafe_path("目标路径过长"))?;
    let print_off = sub_bytes
        .checked_add(2)
        .ok_or_else(|| unsafe_path("目标路径过长"))?;
    let path_bytes = usize::from(sub_bytes) + 2 + usize::from(print_bytes) + 2;
    let data_len = u16::try_from(8 + path_bytes).map_err(|_| unsafe_path("目标路径过长"))?;
    let total_bytes = 8 + usize::from(data_len);
    if total_bytes > MAXIMUM_REPARSE_DATA_BUFFER_SIZE {
        return Err(unsafe_path("重解析数据超出系统上限"));
    }
    let mut buf = Vec::with_capacity(total_bytes);
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&data_len.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&sub_bytes.to_le_bytes());
    buf.extend_from_slice(&print_off.to_le_bytes());
    buf.extend_from_slice(&print_bytes.to_le_bytes());
    for u in sub_u16 {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    for u in print_u16 {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    let dir = child(parent, s, Some(true), false)?;
    let set = unsafe {
        DeviceIoControl(
            handle(&dir),
            FSCTL_SET_REPARSE_POINT,
            Some(buf.as_ptr().cast()),
            buf.len() as _,
            None,
            0,
            Some(&mut 0),
            None,
        )
    };
    if let Err(e) = set {
        let _ = remove(&dir);
        return Err(e.into());
    }
    Ok(dir)
}
pub fn duplicate(src: &File, dst: &File, offset: u64, len: u64) -> Result<()> {
    duplicate_range(src, dst, offset, offset, len)
}

/// 克隆源文件 `src_offset` 到目标文件 `dst_offset` 的簇对齐区间。
/// 保留既有的同偏移接口行为，仅新增不同偏移支持；失败时仍返回 `CLONE_FAILED` 及原始系统错误码。
pub fn duplicate_range(
    src: &File,
    dst: &File,
    src_offset: u64,
    dst_offset: u64,
    len: u64,
) -> Result<()> {
    crate::maybe_fail("storage.duplicate_range", None)?;
    let v = DUPLICATE_EXTENTS_DATA {
        FileHandle: handle(src),
        SourceFileOffset: src_offset as i64,
        TargetFileOffset: dst_offset as i64,
        ByteCount: len as i64,
    };
    control(dst, FSCTL_DUPLICATE_EXTENTS_TO_FILE, &v).map_err(|mut e| {
        e.code = "CLONE_FAILED";
        e
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn sparse_query_ranges_and_pagination() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = tmp.path().join("empty");
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&empty)
            .unwrap();
        sparse(&f, true).unwrap();
        assert!(query_allocated_ranges(&f, 0).unwrap().is_empty());

        let path = tmp.path().join("multi");
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        sparse(&f, true).unwrap();
        // 使用 256 KiB 间隔确保 NTFS 保留多个独立空洞与分配区间。
        let offsets = [256 * 1024u64, 768 * 1024, 1280 * 1024, 1792 * 1024];
        for off in offsets {
            f.seek(SeekFrom::Start(off)).unwrap();
            f.write_all(&[0x5Au8; 4096]).unwrap();
        }
        let total_len = 2 * 1024 * 1024 + 137;
        f.set_len(total_len).unwrap();
        let all = query_allocated_ranges(&f, total_len).unwrap();
        assert!(all.len() >= 2, "应存在多个独立分配区间: {all:?}");
        // 容量为 1 时强制触发 ERROR_MORE_DATA 分页。
        let paged = query_allocated_ranges_with_cap(&f, total_len, 1).unwrap();
        assert_eq!(all, paged);
    }

    #[test]
    fn junction_roundtrip_and_reparse_tag_rejection() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("real_target");
        std::fs::create_dir(&target).unwrap();
        let parent = Chain::open(tmp.path()).unwrap();
        let j = create_junction(parent.last(), "junc", &target).unwrap();
        let read = read_junction_target(&j).unwrap().unwrap();
        assert!(
            clean_local_path_str(&read)
                .unwrap()
                .eq_ignore_ascii_case(&clean_local_path_str(&target).unwrap())
        );
        remove(&j).unwrap();
        drop(j);
        assert!(target.exists());

        // 验证包含中文字符（第 7 字节位于多字节 UTF-8 字符内部）的目标路径不会触发切片 panic。
        let cn_target = tmp.path().join("中文项目").join("子目录");
        std::fs::create_dir_all(&cn_target).unwrap();
        let cn_link = create_junction(parent.last(), "cn_junc", &cn_target).unwrap();
        let cn_read = read_junction_target(&cn_link).unwrap().unwrap();
        assert!(
            clean_local_path_str(&cn_read)
                .unwrap()
                .eq_ignore_ascii_case(&clean_local_path_str(&cn_target).unwrap())
        );
        remove(&cn_link).unwrap();
        drop(cn_link);
        assert!(cn_target.is_dir());

        // 构造 IO_REPARSE_TAG_SYMLINK (0xA000000C) 缓冲区，验证一律返回 UNSUPPORTED_FILE。
        let mut symlink_buf = Vec::new();
        symlink_buf.extend_from_slice(&0xA000_000Cu32.to_le_bytes());
        symlink_buf.extend_from_slice(&12u16.to_le_bytes());
        symlink_buf.extend_from_slice(&0u16.to_le_bytes());
        symlink_buf.extend_from_slice(&[0u8; 12]);
        assert_eq!(
            parse_mount_point_reparse_buffer(&symlink_buf)
                .unwrap_err()
                .code,
            "UNSUPPORTED_FILE"
        );

        // 构造卷挂载点缓冲区 (\??\Volume{...}\) 验证返回 PATH_UNSAFE。
        let vol: Vec<u16> = r"\??\Volume{00000000-0000-0000-0000-000000000001}\"
            .encode_utf16()
            .collect();
        let sub_bytes = (vol.len() * 2) as u16;
        let data_len = 8 + sub_bytes + 4;
        let mut vol_buf = Vec::new();
        vol_buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        vol_buf.extend_from_slice(&data_len.to_le_bytes());
        vol_buf.extend_from_slice(&0u16.to_le_bytes());
        vol_buf.extend_from_slice(&0u16.to_le_bytes());
        vol_buf.extend_from_slice(&sub_bytes.to_le_bytes());
        vol_buf.extend_from_slice(&(sub_bytes + 2).to_le_bytes());
        vol_buf.extend_from_slice(&0u16.to_le_bytes());
        for u in vol {
            vol_buf.extend_from_slice(&u.to_le_bytes());
        }
        vol_buf.extend_from_slice(&[0u8; 4]);
        assert_eq!(
            parse_mount_point_reparse_buffer(&vol_buf).unwrap_err().code,
            "PATH_UNSAFE"
        );
    }

    #[test]
    fn collect_and_restore_readonly_flags_preserves_original_subset() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let ro = root.join("sub/orig_ro.txt");
        let rw = root.join("rw.txt");
        std::fs::write(&ro, b"readonly").unwrap();
        std::fs::write(&rw, b"readwrite").unwrap();
        let mut p = std::fs::metadata(&ro).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(&ro, p).unwrap();

        let chain = Chain::open(&root).unwrap();
        let root_id = id(chain.last()).unwrap();
        let cancel = super::super::CancelToken::default();

        let collected = collect_readonly_paths(chain.last(), &root_id, &cancel).unwrap();
        assert_eq!(collected, vec!["sub/orig_ro.txt".to_string()]);

        // 模拟 Snapshot 发布时全树加保护只读
        set_tree_readonly_verified(chain.last(), &root_id, true, &cancel).unwrap();
        assert!(std::fs::metadata(&rw).unwrap().permissions().readonly());

        // 派生恢复后应仅保留原始只读文件为只读，普通文件恢复可写
        let set: std::collections::BTreeSet<String> = collected.into_iter().collect();
        restore_readonly_flags(chain.last(), &root_id, &set, &cancel).unwrap();
        assert!(std::fs::metadata(&ro).unwrap().permissions().readonly());
        assert!(!std::fs::metadata(&rw).unwrap().permissions().readonly());

        // 清理只读位以便 tempdir 删除
        set_tree_readonly_verified(chain.last(), &root_id, false, &cancel).unwrap();
    }

    #[test]
    fn hash_tree_contents_with_hardlinks_validates_closure_and_detects_split() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("hl");
        std::fs::create_dir_all(&root).unwrap();
        let a = root.join("a.bin");
        let b = root.join("b.bin");
        std::fs::write(&a, b"shared-payload").unwrap();
        std::fs::hard_link(&a, &b).unwrap();

        let chain = Chain::open(&root).unwrap();
        let root_id = id(chain.last()).unwrap();
        let cancel = super::super::CancelToken::default();

        // 默认不启用内部硬链接时拒绝
        assert_eq!(
            hash_tree_contents_verified(chain.last(), &root_id, None, false, &cancel)
                .unwrap_err()
                .code,
            "UNSUPPORTED_FILE"
        );

        // 启用闭合内部硬链接时成功
        let d1 =
            hash_tree_contents_with_hardlinks(chain.last(), &root_id, None, false, true, &cancel)
                .unwrap();
        assert_eq!(d1.file_count, 2);

        // 新增树外硬链接导致未闭合 -> 拒绝
        let outside = tmp.path().join("outside.bin");
        std::fs::hard_link(&a, &outside).unwrap();
        assert_eq!(
            hash_tree_contents_with_hardlinks(chain.last(), &root_id, None, false, true, &cancel,)
                .unwrap_err()
                .code,
            "UNSUPPORTED_FILE"
        );
        std::fs::remove_file(&outside).unwrap();

        // 拆分为两个同内容独立文件后，摘要必须发生变化（检测硬链接拓扑篡改）
        std::fs::remove_file(&b).unwrap();
        std::fs::write(&b, b"shared-payload").unwrap();
        let d2 =
            hash_tree_contents_with_hardlinks(chain.last(), &root_id, None, false, true, &cancel)
                .unwrap();
        assert_ne!(d1.digest, d2.digest);
    }

    #[test]
    fn parallel_remove_tree_verified_handles_high_fanout_readonly_and_junction_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree-to-remove");
        let external = tmp.path().join("external-sentinel");
        std::fs::create_dir_all(root.join("target/debug/deps")).unwrap();
        std::fs::create_dir_all(root.join("target/debug/.fingerprint")).unwrap();
        std::fs::create_dir_all(&external).unwrap();
        std::fs::write(external.join("precious.txt"), b"must-survive").unwrap();

        // 构造触发有界并发阈值的高扇出文件（含只读文件）与指向外部的 Junction
        for i in 0..96 {
            let p = root.join(format!("target/debug/deps/crate_{i}.rlib"));
            std::fs::write(&p, b"artifact").unwrap();
            if i % 3 == 0 {
                let mut perms = std::fs::metadata(&p).unwrap().permissions();
                perms.set_readonly(true);
                std::fs::set_permissions(&p, perms).unwrap();
            }
        }
        for i in 0..48 {
            let sub = root.join(format!("target/debug/.fingerprint/pkg_{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            std::fs::write(sub.join("invoked.timestamp"), b"ts").unwrap();
        }
        let junc = root.join("target").join("debug").join("ext-junction");
        let out = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junc.to_str().unwrap(),
                external.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());

        let parent_chain = Chain::plain(tmp.path()).unwrap();
        let root_chain = Chain::plain(&root).unwrap();
        let root_id = id(root_chain.last()).unwrap();
        drop(root_chain);

        let cancel = super::super::CancelToken::default();
        remove_tree_verified(parent_chain.last(), "tree-to-remove", &root_id, &cancel).unwrap();

        assert!(!root.exists());
        assert_eq!(
            std::fs::read(external.join("precious.txt")).unwrap(),
            b"must-survive"
        );
    }
}
