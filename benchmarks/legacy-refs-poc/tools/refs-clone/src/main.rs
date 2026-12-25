use std::collections::{BTreeMap, HashSet};
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

type HANDLE = isize;
type BOOL = i32;
type DWORD = u32;
type LPDWORD = *mut u32;
type LPVOID = *mut core::ffi::c_void;
type LPCWSTR = *const u16;

const INVALID_HANDLE_VALUE: HANDLE = -1;
const GENERIC_READ: DWORD = 0x8000_0000;
const GENERIC_WRITE: DWORD = 0x4000_0000;
const FILE_SHARE_READ: DWORD = 0x0000_0001;
const FILE_SHARE_WRITE: DWORD = 0x0000_0002;
const FILE_SHARE_DELETE: DWORD = 0x0000_0004;
const OPEN_EXISTING: DWORD = 3;
const CREATE_ALWAYS: DWORD = 2;
const FILE_ATTRIBUTE_NORMAL: DWORD = 0x0000_0080;
const FILE_ATTRIBUTE_SPARSE_FILE: DWORD = 0x0000_0200;
const FILE_ATTRIBUTE_REPARSE_POINT: DWORD = 0x0000_0400;
const FILE_FLAG_SEQUENTIAL_SCAN: DWORD = 0x0800_0000;
const FILE_BEGIN: DWORD = 0;

const FSCTL_SET_SPARSE: DWORD = 0x0009_00C4;
const FSCTL_DUPLICATE_EXTENTS_TO_FILE: DWORD = 0x0009_8344;
const FILE_SUPPORTS_BLOCK_REFCOUNTING: DWORD = 0x0800_0000;

// Max bytes per FSCTL_DUPLICATE_EXTENTS_TO_FILE call (< 4 GiB, cluster aligned)
const MAX_CHUNK_BYTES: i64 = 1024 * 1024 * 1024; // 1 GiB

#[repr(C)]
struct FILETIME {
    dw_low_date_time: DWORD,
    dw_high_date_time: DWORD,
}

#[repr(C)]
struct DUPLICATE_EXTENTS_DATA {
    file_handle: HANDLE,
    source_file_offset: i64,
    target_file_offset: i64,
    byte_count: i64,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(
        lpFileName: LPCWSTR,
        dwDesiredAccess: DWORD,
        dwShareMode: DWORD,
        lpSecurityAttributes: LPVOID,
        dwCreationDisposition: DWORD,
        dwFlagsAndAttributes: DWORD,
        hTemplateFile: HANDLE,
    ) -> HANDLE;
    fn CloseHandle(hObject: HANDLE) -> BOOL;
    fn GetFileSizeEx(hFile: HANDLE, lpFileSize: *mut i64) -> BOOL;
    fn SetFilePointerEx(
        hFile: HANDLE,
        liDistanceToMove: i64,
        lpNewFilePointer: *mut i64,
        dwMoveMethod: DWORD,
    ) -> BOOL;
    fn SetEndOfFile(hFile: HANDLE) -> BOOL;
    fn DeviceIoControl(
        hDevice: HANDLE,
        dwIoControlCode: DWORD,
        lpInBuffer: LPVOID,
        nInBufferSize: DWORD,
        lpOutBuffer: LPVOID,
        nOutBufferSize: DWORD,
        lpBytesReturned: LPDWORD,
        lpOverlapped: LPVOID,
    ) -> BOOL;
    fn GetFileAttributesW(lpFileName: LPCWSTR) -> DWORD;
    fn GetFileTime(
        hFile: HANDLE,
        lpCreationTime: *mut FILETIME,
        lpLastAccessTime: *mut FILETIME,
        lpLastWriteTime: *mut FILETIME,
    ) -> BOOL;
    fn SetFileTime(
        hFile: HANDLE,
        lpCreationTime: *const FILETIME,
        lpLastAccessTime: *const FILETIME,
        lpLastWriteTime: *const FILETIME,
    ) -> BOOL;
    fn GetDiskFreeSpaceW(
        lpRootPathName: LPCWSTR,
        lpSectorsPerCluster: LPDWORD,
        lpBytesPerSector: LPDWORD,
        lpNumberOfFreeClusters: LPDWORD,
        lpTotalNumberOfClusters: LPDWORD,
    ) -> BOOL;
    fn GetVolumeInformationW(
        lpRootPathName: LPCWSTR,
        lpVolumeNameBuffer: *mut u16,
        nVolumeNameSize: DWORD,
        lpVolumeSerialNumber: LPDWORD,
        lpMaximumComponentLength: LPDWORD,
        lpFileSystemFlags: LPDWORD,
        lpFileSystemNameBuffer: *mut u16,
        nFileSystemNameSize: DWORD,
    ) -> BOOL;
    fn GetLastError() -> DWORD;
}

struct HandleGuard(HANDLE);
impl Drop for HandleGuard {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && self.0 != 0 {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn to_wide(s: &OsStr) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_wide().collect();
    v.push(0);
    v
}

fn to_extended_wide(p: &Path) -> Vec<u16> {
    let s = p.as_os_str().to_string_lossy();
    if s.starts_with(r"\\?\") {
        to_wide(p.as_os_str())
    } else {
        let ext = format!(r"\\?\{}", s);
        to_wide(OsStr::new(&ext))
    }
}

fn get_volume_root(p: &Path) -> Option<String> {
    let s = p.to_string_lossy();
    let trimmed = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        Some(format!("{}:\\", bytes[0] as char))
    } else {
        None
    }
}

fn query_volume_info(root: &str) -> Result<(u64, bool, String), String> {
    let wide_root = to_wide(OsStr::new(root));
    let mut sectors_per_cluster: DWORD = 0;
    let mut bytes_per_sector: DWORD = 0;
    let mut free_clusters: DWORD = 0;
    let mut total_clusters: DWORD = 0;
    let ok1 = unsafe {
        GetDiskFreeSpaceW(
            wide_root.as_ptr(),
            &mut sectors_per_cluster,
            &mut bytes_per_sector,
            &mut free_clusters,
            &mut total_clusters,
        )
    };
    if ok1 == 0 {
        return Err(format!("GetDiskFreeSpaceW failed: {}", unsafe { GetLastError() }));
    }
    let cluster_size = (sectors_per_cluster as u64) * (bytes_per_sector as u64);

    let mut vol_name = [0u16; 261];
    let mut fs_name = [0u16; 261];
    let mut serial: DWORD = 0;
    let mut max_comp: DWORD = 0;
    let mut flags: DWORD = 0;
    let ok2 = unsafe {
        GetVolumeInformationW(
            wide_root.as_ptr(),
            vol_name.as_mut_ptr(),
            261,
            &mut serial,
            &mut max_comp,
            &mut flags,
            fs_name.as_mut_ptr(),
            261,
        )
    };
    if ok2 == 0 {
        return Err(format!("GetVolumeInformationW failed: {}", unsafe { GetLastError() }));
    }
    let fs_len = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
    let fs_str = String::from_utf16_lossy(&fs_name[..fs_len]);
    let supports_refcount = (flags & FILE_SUPPORTS_BLOCK_REFCOUNTING) != 0;
    Ok((cluster_size, supports_refcount, fs_str))
}

#[derive(Debug)]
enum CloneOutcome {
    Cloned(u64),
    Empty,
    FallbackCopied(u64, u32),
    Failed(u32, String),
}

fn clone_single_file(
    src: &Path,
    dst: &Path,
    cluster_size: i64,
    allow_fallback: bool,
) -> CloneOutcome {
    let src_w = to_extended_wide(src);
    let dst_w = to_extended_wide(dst);

    let src_attrs = unsafe { GetFileAttributesW(src_w.as_ptr()) };
    if src_attrs == u32::MAX {
        let err = unsafe { GetLastError() };
        return CloneOutcome::Failed(err, format!("GetFileAttributesW failed for {:?}", src));
    }

    let src_handle = unsafe {
        CreateFileW(
            src_w.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null_mut(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_SEQUENTIAL_SCAN,
            0,
        )
    };
    if src_handle == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        return CloneOutcome::Failed(err, format!("Open src failed for {:?}", src));
    }
    let _src_guard = HandleGuard(src_handle);

    let mut file_size: i64 = 0;
    if unsafe { GetFileSizeEx(src_handle, &mut file_size) } == 0 {
        let err = unsafe { GetLastError() };
        return CloneOutcome::Failed(err, format!("GetFileSizeEx failed for {:?}", src));
    }

    let mut ctime = FILETIME { dw_low_date_time: 0, dw_high_date_time: 0 };
    let mut atime = FILETIME { dw_low_date_time: 0, dw_high_date_time: 0 };
    let mut mtime = FILETIME { dw_low_date_time: 0, dw_high_date_time: 0 };
    let has_times = unsafe { GetFileTime(src_handle, &mut ctime, &mut atime, &mut mtime) } != 0;

    let dst_handle = unsafe {
        CreateFileW(
            dst_w.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            ptr::null_mut(),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            0,
        )
    };
    if dst_handle == INVALID_HANDLE_VALUE {
        let err = unsafe { GetLastError() };
        return CloneOutcome::Failed(err, format!("Create dst failed for {:?}", dst));
    }
    let _dst_guard = HandleGuard(dst_handle);

    if file_size == 0 {
        if has_times {
            unsafe {
                SetFileTime(dst_handle, &ctime, &atime, &mtime);
            }
        }
        return CloneOutcome::Empty;
    }

    // Set target sparse temporarily before SetEndOfFile so ReFS does not
    // pre-allocate physical clusters that must be asynchronously freed after cloning.
    let src_is_sparse = (src_attrs & FILE_ATTRIBUTE_SPARSE_FILE) != 0;
    {
        let mut sparse_on: u8 = 1;
        let mut bytes_ret: DWORD = 0;
        unsafe {
            DeviceIoControl(
                dst_handle,
                FSCTL_SET_SPARSE,
                (&mut sparse_on as *mut u8) as LPVOID,
                1,
                ptr::null_mut(),
                0,
                &mut bytes_ret,
                ptr::null_mut(),
            );
        }
    }

    // Set target file size to match source file size
    if unsafe { SetFilePointerEx(dst_handle, file_size, ptr::null_mut(), FILE_BEGIN) } == 0 {
        let err = unsafe { GetLastError() };
        return CloneOutcome::Failed(err, format!("SetFilePointerEx failed for {:?}", dst));
    }
    if unsafe { SetEndOfFile(dst_handle) } == 0 {
        let err = unsafe { GetLastError() };
        return CloneOutcome::Failed(err, format!("SetEndOfFile failed for {:?}", dst));
    }

    // Round total byte count up to cluster_size for final partial cluster at EOF
    let total_aligned = ((file_size + cluster_size - 1) / cluster_size) * cluster_size;
    let mut offset: i64 = 0;
    let mut clone_err: Option<DWORD> = None;

    while offset < total_aligned {
        let remaining = total_aligned - offset;
        let chunk = if remaining > MAX_CHUNK_BYTES {
            MAX_CHUNK_BYTES
        } else {
            remaining
        };
        let mut req = DUPLICATE_EXTENTS_DATA {
            file_handle: src_handle,
            source_file_offset: offset,
            target_file_offset: offset,
            byte_count: chunk,
        };
        let mut bytes_ret: DWORD = 0;
        let ok = unsafe {
            DeviceIoControl(
                dst_handle,
                FSCTL_DUPLICATE_EXTENTS_TO_FILE,
                (&mut req as *mut DUPLICATE_EXTENTS_DATA) as LPVOID,
                std::mem::size_of::<DUPLICATE_EXTENTS_DATA>() as DWORD,
                ptr::null_mut(),
                0,
                &mut bytes_ret,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            clone_err = Some(unsafe { GetLastError() });
            break;
        }
        offset += chunk;
    }

    if clone_err.is_none() && !src_is_sparse {
        let mut sparse_off: u8 = 0;
        let mut bytes_ret: DWORD = 0;
        unsafe {
            DeviceIoControl(
                dst_handle,
                FSCTL_SET_SPARSE,
                (&mut sparse_off as *mut u8) as LPVOID,
                1,
                ptr::null_mut(),
                0,
                &mut bytes_ret,
                ptr::null_mut(),
            );
        }
    }

    if let Some(err) = clone_err {
        drop(_dst_guard);
        drop(_src_guard);
        if allow_fallback {
            match fs::copy(src, dst) {
                Ok(n) => {
                    if has_times {
                        let h = unsafe {
                            CreateFileW(
                                dst_w.as_ptr(),
                                GENERIC_WRITE,
                                FILE_SHARE_READ | FILE_SHARE_WRITE,
                                ptr::null_mut(),
                                OPEN_EXISTING,
                                FILE_ATTRIBUTE_NORMAL,
                                0,
                            )
                        };
                        if h != INVALID_HANDLE_VALUE {
                            let _g = HandleGuard(h);
                            unsafe {
                                SetFileTime(h, &ctime, &atime, &mtime);
                            }
                        }
                    }
                    return CloneOutcome::FallbackCopied(n, err);
                }
                Err(e) => {
                    return CloneOutcome::Failed(err, format!("Clone err {} & fallback copy err: {}", err, e));
                }
            }
        } else {
            let _ = fs::remove_file(dst);
            return CloneOutcome::Failed(err, format!("FSCTL_DUPLICATE_EXTENTS_TO_FILE error {}", err));
        }
    }

    if has_times {
        unsafe {
            SetFileTime(dst_handle, &ctime, &atime, &mtime);
        }
    }

    CloneOutcome::Cloned(file_size as u64)
}

fn collect_tree(
    src_root: &Path,
    dst_root: &Path,
    rel: &Path,
    excludes: &HashSet<String>,
    dirs: &mut Vec<PathBuf>,
    files: &mut Vec<(PathBuf, PathBuf)>,
    skipped_reparse: &mut u64,
) -> io::Result<()> {
    let cur_src = if rel.as_os_str().is_empty() {
        src_root.to_path_buf()
    } else {
        src_root.join(rel)
    };
    let cur_dst = if rel.as_os_str().is_empty() {
        dst_root.to_path_buf()
    } else {
        dst_root.join(rel)
    };
    dirs.push(cur_dst);

    for entry in fs::read_dir(&cur_src)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy().to_string();
        if excludes.contains(&name_str) {
            continue;
        }
        let child_src = entry.path();
        let child_rel = rel.join(&name);
        let child_dst = dst_root.join(&child_rel);

        let w = to_extended_wide(&child_src);
        let attrs = unsafe { GetFileAttributesW(w.as_ptr()) };
        if attrs != u32::MAX && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            *skipped_reparse += 1;
            continue;
        }

        let ft = entry.file_type()?;
        if ft.is_dir() {
            collect_tree(src_root, dst_root, &child_rel, excludes, dirs, files, skipped_reparse)?;
        } else if ft.is_file() {
            files.push((child_src, child_dst));
        }
    }
    Ok(())
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.len() < 3 {
        eprintln!("Usage: refs-clone <src> <dst> [--threads N] [--exclude NAME]... [--no-fallback]");
        std::process::exit(2);
    }
    let src = PathBuf::from(&args[1]);
    let dst = PathBuf::from(&args[2]);
    let mut threads: usize = thread::available_parallelism().map(|n| n.get().min(8)).unwrap_or(4);
    let mut excludes: HashSet<String> = HashSet::new();
    let mut allow_fallback = true;

    let mut i = 3;
    while i < args.len() {
        match args[i].as_str() {
            "--threads" => {
                i += 1;
                threads = args[i].parse().unwrap_or(4).max(1);
            }
            "--exclude" => {
                i += 1;
                excludes.insert(args[i].clone());
            }
            "--no-fallback" => {
                allow_fallback = false;
            }
            other => {
                eprintln!("Unknown arg: {}", other);
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let start = Instant::now();
    let src_abs = fs::canonicalize(&src).unwrap_or_else(|_| src.clone());
    let vol_root = get_volume_root(&src_abs).unwrap_or_else(|| "R:\\".to_string());
    let (cluster_size, supports_refcount, fs_name) = match query_volume_info(&vol_root) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Volume query error: {}", e);
            std::process::exit(1);
        }
    };

    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut skipped_reparse: u64 = 0;

    if src.is_file() {
        if let Some(p) = dst.parent() {
            let _ = fs::create_dir_all(p);
        }
        files.push((src.clone(), dst.clone()));
    } else {
        if let Err(e) = collect_tree(&src, &dst, Path::new(""), &excludes, &mut dirs, &mut files, &mut skipped_reparse) {
            eprintln!("Walk error: {}", e);
            std::process::exit(1);
        }
        for d in &dirs {
            if let Err(e) = fs::create_dir_all(d) {
                eprintln!("Create dir error {:?}: {}", d, e);
                std::process::exit(1);
            }
        }
    }

    let total_files = files.len() as u64;
    let cloned_files = Arc::new(AtomicU64::new(0));
    let empty_files = Arc::new(AtomicU64::new(0));
    let fallback_files = Arc::new(AtomicU64::new(0));
    let failed_files = Arc::new(AtomicU64::new(0));
    let logical_bytes = Arc::new(AtomicU64::new(0));
    let fallback_bytes = Arc::new(AtomicU64::new(0));
    let fallback_errors: Arc<Mutex<BTreeMap<u32, u64>>> = Arc::new(Mutex::new(BTreeMap::new()));
    let fail_samples: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let files_arc = Arc::new(files);
    let next_idx = Arc::new(AtomicU64::new(0));

    let worker_count = threads.min(files_arc.len().max(1));
    let mut handles = Vec::with_capacity(worker_count);

    for _ in 0..worker_count {
        let files_ref = Arc::clone(&files_arc);
        let idx_ref = Arc::clone(&next_idx);
        let cloned_ref = Arc::clone(&cloned_files);
        let empty_ref = Arc::clone(&empty_files);
        let fb_ref = Arc::clone(&fallback_files);
        let fail_ref = Arc::clone(&failed_files);
        let bytes_ref = Arc::clone(&logical_bytes);
        let fb_bytes_ref = Arc::clone(&fallback_bytes);
        let fb_errs_ref = Arc::clone(&fallback_errors);
        let fail_samples_ref = Arc::clone(&fail_samples);
        let csize = cluster_size as i64;

        handles.push(thread::spawn(move || {
            loop {
                let idx = idx_ref.fetch_add(1, Ordering::Relaxed) as usize;
                if idx >= files_ref.len() {
                    break;
                }
                let (ref s, ref d) = files_ref[idx];
                match clone_single_file(s, d, csize, allow_fallback) {
                    CloneOutcome::Cloned(n) => {
                        cloned_ref.fetch_add(1, Ordering::Relaxed);
                        bytes_ref.fetch_add(n, Ordering::Relaxed);
                    }
                    CloneOutcome::Empty => {
                        empty_ref.fetch_add(1, Ordering::Relaxed);
                    }
                    CloneOutcome::FallbackCopied(n, err_code) => {
                        fb_ref.fetch_add(1, Ordering::Relaxed);
                        bytes_ref.fetch_add(n, Ordering::Relaxed);
                        fb_bytes_ref.fetch_add(n, Ordering::Relaxed);
                        let mut map = fb_errs_ref.lock().unwrap();
                        *map.entry(err_code).or_insert(0) += 1;
                    }
                    CloneOutcome::Failed(err_code, msg) => {
                        fail_ref.fetch_add(1, Ordering::Relaxed);
                        let mut samples = fail_samples_ref.lock().unwrap();
                        if samples.len() < 10 {
                            samples.push(format!("err={}: {}", err_code, msg));
                        }
                    }
                }
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }

    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    let fb_map = fallback_errors.lock().unwrap();
    let fb_json: Vec<String> = fb_map.iter().map(|(k, v)| format!("\"{}\":{}", k, v)).collect();
    let samples = fail_samples.lock().unwrap();
    let samples_json: Vec<String> = samples
        .iter()
        .map(|s| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();

    println!(
        "{{\"fs\":\"{}\",\"cluster_size\":{},\"supports_block_refcounting\":{},\"threads\":{},\"dirs\":{},\"total_files\":{},\"cloned_files\":{},\"empty_files\":{},\"fallback_files\":{},\"failed_files\":{},\"skipped_reparse\":{},\"logical_bytes\":{},\"fallback_bytes\":{},\"elapsed_ms\":{:.2},\"fallback_error_codes\":{{{}}},\"fail_samples\":[{}]}}",
        fs_name,
        cluster_size,
        supports_refcount,
        worker_count,
        dirs.len(),
        total_files,
        cloned_files.load(Ordering::Relaxed),
        empty_files.load(Ordering::Relaxed),
        fallback_files.load(Ordering::Relaxed),
        failed_files.load(Ordering::Relaxed),
        skipped_reparse,
        logical_bytes.load(Ordering::Relaxed),
        fallback_bytes.load(Ordering::Relaxed),
        elapsed_ms,
        fb_json.join(","),
        samples_json.join(",")
    );

    if failed_files.load(Ordering::Relaxed) > 0 {
        std::process::exit(1);
    }
}
