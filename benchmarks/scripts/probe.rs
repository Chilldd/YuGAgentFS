use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    thread,
};
#[repr(C)]
struct Range {
    source: isize,
    from: i64,
    to: i64,
    len: i64,
}
const _: () = assert!(size_of::<Range>() == 32 && std::mem::offset_of!(Range, len) == 24);
#[link(name = "kernel32")]
extern "system" {
    fn DeviceIoControl(
        h: isize,
        code: u32,
        data: *mut u8,
        size: u32,
        out: *mut u8,
        n: u32,
        done: *mut u32,
        ov: *mut u8,
    ) -> i32;
}
fn ctl<T>(f: &File, code: u32, data: &mut T) -> io::Result<()> {
    let mut done = 0;
    let ok = unsafe {
        DeviceIoControl(
            f.as_raw_handle() as _,
            code,
            std::ptr::from_mut(data).cast(),
            size_of::<T>() as _,
            std::ptr::null_mut(),
            0,
            &mut done,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
// 仅适用于实验卷 4096 字节簇。输入由夹具限定在新建目录内。
fn one(a: &Path, b: &Path, physical: bool, cancel: &Path) -> io::Result<u64> {
    let mut src = OpenOptions::new().read(true).share_mode(1).open(a)?;
    let m = src.metadata()?;
    let mut dst = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(b)?;
    let result = (|| {
        let mut off = 0;
        if !physical {
            let sparse = m.file_attributes() & 512 != 0;
            if m.len() > 0 || sparse {
                ctl(&dst, 0x900c4, &mut 1u8)?;
            }
            dst.set_len(m.len())?;
            let aligned = m.len() / 4096 * 4096;
            while off < aligned {
                if cancel.exists() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let len = (aligned - off).min(1 << 30);
                ctl(
                    &dst,
                    0x98344,
                    &mut Range {
                        source: src.as_raw_handle() as _,
                        from: off as _,
                        to: off as _,
                        len: len as _,
                    },
                )?;
                off += len;
            }
            src.seek(SeekFrom::Start(off))?;
            dst.seek(SeekFrom::Start(off))?;
        }
        let mut buf = vec![0; (m.len() - off).clamp(1, 1 << 20) as usize];
        while off < m.len() {
            let n = src.read(&mut buf)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            dst.write_all(&buf[..n])?;
            off += n as u64;
        }
        if !physical && m.len() > 0 && m.file_attributes() & 512 == 0 {
            ctl(&dst, 0x900c4, &mut 0u8)?;
        }
        dst.set_modified(m.modified()?)?;
        Ok(if physical { m.len() } else { m.len() % 4096 })
    })();
    drop(dst);
    if result.is_err() {
        fs::remove_file(b)?;
    }
    result
}
pub fn trial(
    src: &Path,
    dst: &Path,
    n: usize,
    physical: bool,
    cancel: &Path,
) -> io::Result<(usize, u64)> {
    if !matches!(n, 1 | 4 | 8 | 16) || !src.is_absolute() || !dst.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let parent = dst.parent().ok_or(io::ErrorKind::InvalidInput)?;
    for p in src.ancestors().chain(parent.ancestors()) {
        if fs::symlink_metadata(p)?.file_attributes() & 1024 != 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
    }
    let source = src.canonicalize()?;
    let target = parent
        .canonicalize()?
        .join(dst.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    if source.starts_with(&target)
        || target.starts_with(&source)
        || source.components().next() != target.components().next()
        || dst.try_exists()?
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut stack = vec![(src.to_owned(), dst.to_owned())];
    let mut files = vec![];
    while let Some((a, b)) = stack.pop() {
        if cancel.exists() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        fs::create_dir(&b)?;
        for e in fs::read_dir(a)? {
            let e = e?;
            let p = b.join(e.file_name());
            let m = e.metadata()?;
            if m.file_attributes() & 1024 != 0 {
                return Err(io::ErrorKind::Unsupported.into());
            }
            if m.is_dir() {
                stack.push((e.path(), p))
            } else {
                files.push((e.path(), p))
            }
        }
    }
    let bytes = AtomicU64::new(0);
    thread::scope(|s| {
        let mut jobs = vec![];
        for i in 0..n {
            let files = &files;
            let bytes = &bytes;
            jobs.push(s.spawn(move || -> io::Result<()> {
                for (a, b) in files.iter().skip(i).step_by(n) {
                    if cancel.exists() {
                        return Err(io::ErrorKind::Interrupted.into());
                    }
                    bytes.fetch_add(one(a, b, physical, cancel)?, Ordering::Relaxed);
                }
                Ok(())
            }));
        }
        for job in jobs {
            job.join().map_err(|_| io::Error::other("worker"))??;
        }
        Ok((files.len(), bytes.load(Ordering::Relaxed)))
    })
}
