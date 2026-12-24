use super::Capabilities;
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
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
    open_relative(parent, s, create_dir, read, false)
}
pub fn reopen_owned(parent: &File, s: &str) -> Result<File> {
    open_relative(parent, s, None, false, true)
}
fn open_relative(
    parent: &File,
    s: &str,
    create_dir: Option<bool>,
    read: bool,
    delete: bool,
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
    if delete {
        access |= DELETE;
    }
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
    let share = if read || create_dir.is_some() {
        FILE_SHARE_READ
    } else {
        FILE_SHARE_READ | FILE_SHARE_WRITE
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
    let mut buf = vec![0u16; 32768];
    let len = unsafe { GetFinalPathNameByHandleW(handle(f), &mut buf, VOLUME_NAME_GUID) } as usize;
    if len == 0 {
        return Err(io::Error::last_os_error().into());
    }
    if len >= buf.len() {
        return Err(unsafe_path("路径过长"));
    }
    String::from_utf16(&buf[..len]).map_err(|_| unsafe_path("无法无损表示路径"))
}
pub(crate) fn capabilities(f: &File) -> Result<Capabilities> {
    let path = final_path(f)?;
    let guid = path
        .split_once("}\\")
        .ok_or_else(|| unsafe_path("无法解析卷 GUID"))?
        .0
        .to_owned()
        + "}\\";
    describe(&guid)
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
pub(super) fn inspect(f: &File) -> Result<super::Meta> {
    let b = basic(f)?;
    reject_link(f)?;
    let st: FILE_STANDARD_INFO = info(f, FileStandardInfo)?;
    let dir = st.Directory;
    if !dir && st.NumberOfLinks != 1 {
        return Err(unsupported("不支持多硬链接"));
    }
    if b.FileAttributes & !(0x01 | 0x02 | 0x04 | 0x10 | 0x20 | 0x80 | 0x2000) != 0 {
        return Err(unsupported(&format!(
            "不支持的属性 0x{:x}，包括稀疏、压缩、加密或完整性设置",
            b.FileAttributes
        )));
    }
    inherited_acl(f)?;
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
    })
}
pub fn names(f: &File, cancel: &super::CancelToken) -> Result<Vec<String>> {
    let mut buf = vec![0u64; 8192];
    let mut names = vec![];
    loop {
        cancel.check()?;
        match unsafe {
            GetFileInformationByHandleEx(
                handle(f),
                FileIdBothDirectoryInfo,
                buf.as_mut_ptr().cast(),
                (buf.len() * 8) as _,
            )
        } {
            Err(e) if e.code() == ERROR_NO_MORE_FILES.to_hresult() => return Ok(names),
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
                names.push(n)
            }
            if entry.NextEntryOffset == 0 {
                break;
            }
            off += entry.NextEntryOffset as usize;
        }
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
// 按父句柄逐级安全清空目录内容。遇到重解析点只删除链接项本身，绝不进入目标。
pub(crate) fn clear_dir_verified(
    dir: &File,
    expected: &Id,
    keep_name: Option<&str>,
    cancel: &super::CancelToken,
) -> Result<()> {
    cancel.check()?;
    reject_link(dir)?;
    if id(dir)? != *expected {
        return Err(unsafe_path("目录身份已改变，停止清理"));
    }
    if !dir.metadata()?.is_dir() {
        return Err(unsafe_path("目标不是目录"));
    }
    clear_dir_inner(dir, keep_name, cancel)
}
fn clear_dir_inner(dir: &File, keep_name: Option<&str>, cancel: &super::CancelToken) -> Result<()> {
    for entry in names(dir, cancel)? {
        cancel.check()?;
        if keep_name.is_some_and(|k| entry.eq_ignore_ascii_case(k)) {
            continue;
        }
        let item = reopen_owned(dir, &entry)?;
        if !is_link(&item)? && item.metadata()?.is_dir() {
            clear_dir_inner(&item, None, cancel)?;
        }
        remove(&item)?;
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
    let root = reopen_owned(parent, n)?;
    clear_dir_verified(&root, expected, None, cancel)?;
    remove(&root)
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
pub(super) fn finish(f: &File, m: &super::Meta) -> Result<()> {
    let attrs = m.attrs & !FILE_ATTRIBUTE_DIRECTORY.0;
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
        || (!m.dir && f.metadata()?.len() != m.len)
    {
        return Err(Error::new(
            "VALIDATION_FAILED",
            "validate",
            "目标长度、属性或修改时间不一致",
        ));
    }
    Ok(())
}
use windows::Win32::System::{IO::DeviceIoControl, Ioctl::*};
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
pub fn duplicate(src: &File, dst: &File, offset: u64, len: u64) -> Result<()> {
    let v = DUPLICATE_EXTENTS_DATA {
        FileHandle: handle(src),
        SourceFileOffset: offset as i64,
        TargetFileOffset: offset as i64,
        ByteCount: len as i64,
    };
    control(dst, FSCTL_DUPLICATE_EXTENTS_TO_FILE, &v).map_err(|mut e| {
        e.code = "CLONE_FAILED";
        e
    })
}
