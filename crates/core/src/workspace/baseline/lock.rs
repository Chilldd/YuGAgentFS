use crate::{
    Result,
    storage::platform::{name, open_lock_file, try_lock_file},
    workspace::is_not_found,
};
use std::fs::File;

#[derive(Debug)]
pub(in crate::workspace) struct BaselineLock {
    file: File,
}

impl BaselineLock {
    fn file_name(baseline_id: &str) -> Result<String> {
        let f = format!(".lock-{baseline_id}");
        name(&f)?;
        Ok(f)
    }

    pub(in crate::workspace) fn try_shared(
        records_dir: &File,
        baseline_id: &str,
    ) -> Result<Option<Self>> {
        let fname = Self::file_name(baseline_id)?;
        let file = open_lock_file(records_dir, &fname, true)?;
        if try_lock_file(&file, false)? {
            Ok(Some(Self { file }))
        } else {
            Ok(None)
        }
    }

    pub(in crate::workspace) fn try_exclusive(
        records_dir: &File,
        baseline_id: &str,
    ) -> Result<Option<Self>> {
        let fname = Self::file_name(baseline_id)?;
        let file = open_lock_file(records_dir, &fname, true)?;
        if try_lock_file(&file, true)? {
            Ok(Some(Self { file }))
        } else {
            Ok(None)
        }
    }

    pub(in crate::workspace) fn is_write_locked(
        records_dir: &File,
        baseline_id: &str,
    ) -> Result<bool> {
        let fname = Self::file_name(baseline_id)?;
        let file = match open_lock_file(records_dir, &fname, false) {
            Ok(f) => f,
            Err(e) if is_not_found(&e) => return Ok(false),
            Err(e) => return Err(e),
        };
        Ok(!try_lock_file(&file, false)?)
    }

    pub(in crate::workspace) fn unlink(self) {
        let _ = crate::storage::platform::remove(&self.file);
    }
}
