use crate::{
    Result,
    storage::platform::{name, open_lock_file, try_lock_file},
    workspace::is_not_found,
};
use std::fs::File;

/// 受管不可变对象（Baseline / Snapshot）的跨进程共享读锁与排他写/删锁。
#[derive(Debug)]
pub(crate) struct ImmutableLock {
    file: File,
}

impl ImmutableLock {
    fn file_name(id: &str) -> Result<String> {
        let f = format!(".lock-{id}");
        name(&f)?;
        Ok(f)
    }

    pub(crate) fn try_shared(records_dir: &File, id: &str) -> Result<Option<Self>> {
        let fname = Self::file_name(id)?;
        let file = open_lock_file(records_dir, &fname, true)?;
        if try_lock_file(&file, false)? {
            Ok(Some(Self { file }))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn try_exclusive(records_dir: &File, id: &str) -> Result<Option<Self>> {
        let fname = Self::file_name(id)?;
        let file = open_lock_file(records_dir, &fname, true)?;
        if try_lock_file(&file, true)? {
            Ok(Some(Self { file }))
        } else {
            Ok(None)
        }
    }

    pub(crate) fn is_write_locked(records_dir: &File, id: &str) -> Result<bool> {
        let fname = Self::file_name(id)?;
        let file = match open_lock_file(records_dir, &fname, false) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(!try_lock_file(&file, false)?)
    }

    pub(crate) fn unlink(self) {
        let _ = crate::storage::platform::remove(&self.file);
    }
}
