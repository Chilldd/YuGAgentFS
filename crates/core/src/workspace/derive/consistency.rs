use super::*;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

struct FingerprintEntry {
    rel: String,
    fid: Id,
    len: u64,
    mtime: i64,
    change: i64,
    attrs: u32,
}

fn read_handle_entry(file: &File, rel: String) -> Result<FingerprintEntry> {
    let info = basic(file)?;
    let fid = id(file)?;
    let is_dir = info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
    let len = if is_dir {
        0
    } else {
        u64::try_from(standard_info(file)?.EndOfFile).unwrap_or(0)
    };
    Ok(FingerprintEntry {
        rel,
        fid,
        len,
        mtime: info.LastWriteTime,
        change: info.ChangeTime,
        attrs: info.FileAttributes,
    })
}

fn feed_entry(h: &mut Sha256, e: &FingerprintEntry) {
    h.update(e.rel.as_bytes());
    h.update(b"\0");
    h.update(e.fid.0.to_le_bytes());
    h.update(e.fid.1);
    h.update(e.len.to_le_bytes());
    h.update(e.mtime.to_le_bytes());
    h.update(e.change.to_le_bytes());
    h.update(e.attrs.to_le_bytes());
}

/// 并发遍历目录树并收集全部实时句柄元数据，最后按确定性相对路径排序供哈希计算。
///
/// 严格保留硬链接元数据准确性：目录枚举仅用于获取子项名称，所有文件与目录的元数据
/// 均通过 `open_relative_attrs`（不跟随重解析点）从内核对象句柄实时获取，避免使用
/// 目录项中可能滞后的硬链接时间戳。
fn collect_tree_entries(
    initial_dirs: Vec<(Arc<File>, String)>,
    mut entries: Vec<FingerprintEntry>,
    cancel: &CancelToken,
) -> Result<Vec<FingerprintEntry>> {
    if initial_dirs.is_empty() {
        return Ok(entries);
    }

    let workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(16);

    // 共享工作队列：每条任务为一个已打开且非重解析点的目录句柄及其相对路径
    let queue = Mutex::new(VecDeque::from(initial_dirs));
    let active = std::sync::atomic::AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let err_lock: Mutex<Option<Error>> = Mutex::new(None);
    let per_thread_results: Vec<Mutex<Vec<FingerprintEntry>>> =
        (0..workers).map(|_| Mutex::new(Vec::new())).collect();
    let cond = std::sync::Condvar::new();

    std::thread::scope(|scope| {
        let mut joins = Vec::with_capacity(workers);
        for tid in 0..workers {
            let q = &queue;
            let act = &active;
            let stp = &stop;
            let el = &err_lock;
            let out_slot = &per_thread_results[tid];
            let cv = &cond;
            match std::thread::Builder::new().spawn_scoped(scope, move || {
                let mut local_entries = Vec::with_capacity(256);
                let mut buf = vec![0u64; 8192];
                loop {
                    let task = {
                        let mut guard = q.lock().unwrap();
                        loop {
                            if stp.load(Ordering::Acquire) || cancel.is_cancelled() {
                                cv.notify_all();
                                break None;
                            }
                            if let Some(item) = guard.pop_front() {
                                act.fetch_add(1, Ordering::AcqRel);
                                break Some(item);
                            }
                            if act.load(Ordering::Acquire) == 0 {
                                cv.notify_all();
                                break None;
                            }
                            guard = cv.wait(guard).unwrap();
                        }
                    };
                    let Some((dir_handle, rel)) = task else {
                        break;
                    };

                    let step_res = (|| -> Result<Vec<(Arc<File>, String)>> {
                        let children = dir_entries_with_attrs(&dir_handle, &mut buf, cancel)?;
                        let mut sub_dirs = Vec::new();
                        for (name, attrs) in children {
                            cancel.check()?;
                            if excluded_extra(Path::new(&name)) {
                                continue;
                            }
                            let sub_rel = if rel.is_empty() {
                                name.clone()
                            } else {
                                format!("{rel}/{name}")
                            };
                            let looks_like_dir = attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0
                                && attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0;
                            let child_f = if looks_like_dir {
                                child(&dir_handle, &name, None, false)?
                            } else {
                                open_relative_attrs(&dir_handle, &name)?
                            };
                            let entry = read_handle_entry(&child_f, sub_rel.clone())?;
                            let is_dir = entry.attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0
                                && entry.attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0;
                            local_entries.push(entry);
                            if is_dir {
                                let dir_f = if looks_like_dir {
                                    child_f
                                } else {
                                    child(&dir_handle, &name, None, false)?
                                };
                                sub_dirs.push((Arc::new(dir_f), sub_rel));
                            }
                        }
                        Ok(sub_dirs)
                    })();

                    match step_res {
                        Ok(sub_dirs) => {
                            let mut guard = q.lock().unwrap();
                            let pushed = !sub_dirs.is_empty();
                            for sd in sub_dirs {
                                guard.push_back(sd);
                            }
                            let prev = act.fetch_sub(1, Ordering::AcqRel);
                            if pushed || (prev == 1 && guard.is_empty()) {
                                cv.notify_all();
                            }
                        }
                        Err(e) => {
                            stp.store(true, Ordering::Release);
                            el.lock().unwrap().get_or_insert(e);
                            act.fetch_sub(1, Ordering::AcqRel);
                            cv.notify_all();
                            break;
                        }
                    }
                }
                *out_slot.lock().unwrap() = local_entries;
            }) {
                Ok(j) => joins.push(j),
                Err(e) => {
                    stop.store(true, Ordering::Release);
                    err_lock.lock().unwrap().get_or_insert(Error::from(e));
                    cond.notify_all();
                    break;
                }
            }
        }
        for j in joins {
            if j.join().is_err() {
                stop.store(true, Ordering::Release);
                err_lock.lock().unwrap().get_or_insert(Error::new(
                    "INTERNAL_ERROR",
                    "verify",
                    "指纹扫描线程异常",
                ));
            }
        }
    });

    if let Some(e) = err_lock.into_inner().unwrap() {
        return Err(e);
    }
    cancel.check()?;
    for slot in per_thread_results {
        entries.extend(slot.into_inner().unwrap());
    }
    Ok(entries)
}

/// 计算单文件或目录递归稳定性指纹，用于采集前后复核来源未发生并发变更。
///
/// 目录枚举只取名称，所有元数据从相对打开的句柄获取。硬链接的目录项可能仍保留
/// 其他链接写入前的时间戳，传输打开文件后才刷新，不能用作前后两次校验的依据。
/// 不跟随重解析点，不读取文件内容。
pub(super) fn fingerprint_rel_paths(
    root: &Path,
    rel_paths: &[String],
    cancel: &CancelToken,
) -> Result<String> {
    if rel_paths.is_empty() {
        return Ok(format!("{:x}", Sha256::new().finalize()));
    }
    let mut hasher = Sha256::new();
    let mut sorted: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
    sorted.sort();
    let mut missing_paths = Vec::new();
    let mut initial_entries = Vec::new();
    let mut initial_dirs = Vec::new();
    for rel in sorted {
        cancel.check()?;
        let norm = normalize_rel_path(rel);
        if norm.is_empty() {
            continue;
        }
        relative(&norm)?;
        let full = root.join(&norm);
        let chain = match Chain::open(&full) {
            Ok(c) => c,
            Err(e) if is_not_found(&e) => {
                missing_paths.push(norm);
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut nodes = chain.nodes;
        let leaf = nodes.pop().unwrap();
        let entry = read_handle_entry(&leaf, norm.clone())?;
        let is_dir = entry.attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0
            && entry.attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0;
        initial_entries.push(entry);
        if is_dir {
            initial_dirs.push((Arc::new(leaf), norm));
        }
    }

    let mut all_entries = collect_tree_entries(initial_dirs, initial_entries, cancel)?;
    all_entries.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    for m in missing_paths {
        hasher.update(format!("{m}:missing\n").as_bytes());
    }
    for e in &all_entries {
        feed_entry(&mut hasher, e);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub(in crate::workspace) fn source_lease(root: &Path, dry: bool) -> Result<Option<WorkspaceLock>> {
    if dry {
        return Ok(None);
    }
    let key = format!("source-{:?}", id(Chain::open(root)?.last())?);
    WorkspaceLock::try_acquire(&key)?
        .map(Some)
        .ok_or_else(|| Error::new("WORKSPACE_IN_USE", "lock", "来源正在被其他派生操作使用"))
}

pub(in crate::workspace) fn tree_stamp(root: &Path, cancel: &CancelToken) -> Result<String> {
    let mut nodes = Chain::open(root)?.nodes;
    let leaf = nodes.pop().unwrap();
    let entry = read_handle_entry(&leaf, String::new())?;
    let is_dir = entry.attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0
        && entry.attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0;
    let initial_dirs = if is_dir {
        vec![(Arc::new(leaf), String::new())]
    } else {
        vec![]
    };
    let mut all_entries = collect_tree_entries(initial_dirs, vec![entry], cancel)?;
    all_entries.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    let mut h = Sha256::new();
    for e in &all_entries {
        feed_entry(&mut h, e);
    }
    Ok(format!("{:x}", h.finalize()))
}
