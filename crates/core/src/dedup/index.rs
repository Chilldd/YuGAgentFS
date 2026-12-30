//! 每个受管根独立建立索引。仅以本轮扫描得到的身份查询，永不从数据库打开候选路径。
use super::{
    IndexMode,
    crypto::hex_bytes,
    scan::{ScanRoot, ScannedFile},
};
use crate::{
    CancelToken, Result,
    storage::platform::{Chain, open_lock_file, standard_info, try_lock_file},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    collections::HashMap,
    fs::{self, File},
    time::Duration,
};

type DbResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const VERSION: i64 = 1;
const BATCH: usize = 256;

#[derive(Default)]
pub(super) struct Cache {
    pub quick: HashMap<usize, String>,
    pub full: HashMap<usize, String>,
    stores: HashMap<String, Store>,
}

struct Store {
    conn: Connection,
    _lock: File,
    _dir: Chain,
}

impl Store {
    fn open(root: &ScanRoot, mode: IndexMode, batch: &str) -> DbResult<Self> {
        let home = crate::stats::store::resolve_home_dir()?;
        let dir = home.join("dedup");
        if crate::storage::path_identity::path_is_within(&dir, &root.path) {
            return Err("索引目录不能位于业务工作空间内".into());
        }
        let _home = Chain::plain(&home)?;
        fs::create_dir_all(&dir)?;
        let anchor = Chain::plain(&dir)?;
        let key = format!(
            "{:016x}-{}",
            root.expected_id.0,
            hex_bytes(&root.expected_id.1)
        );
        let lock = open_lock_file(anchor.last(), &format!("{key}.lock"), true)?;
        if !try_lock_file(&lock, true)? {
            return Err("索引正被其他操作使用".into());
        }
        let path = dir.join(format!("{key}.sqlite"));
        // 拒绝链接数据库及其日志。重建时隔离旧库，不覆盖原文件。
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let name = format!("{key}.sqlite{suffix}");
            let file = dir.join(&name);
            if !file.try_exists()? {
                continue;
            }
            let handle = crate::storage::platform::open_scan_entry(anchor.last(), &name)?;
            let info = standard_info(&handle)?;
            if info.Directory
                || info.NumberOfLinks != 1
                || crate::storage::platform::is_link(&handle)?
            {
                return Err("索引文件不是普通单链接文件".into());
            }
            drop(handle);
            if mode == IndexMode::Rebuild {
                fs::rename(file, dir.join(format!("{name}.{batch}.bak")))?;
            }
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::ZERO)?;
        conn.execute_batch(
            "PRAGMA trusted_schema=OFF; PRAGMA cache_size=-512;
            CREATE TABLE IF NOT EXISTS files(
            volume TEXT, id TEXT, created INTEGER, size INTEGER, mtime INTEGER, changed INTEGER,
            attrs INTEGER, path TEXT, quick TEXT, full_hash TEXT, version INTEGER,
            status TEXT, batch TEXT, PRIMARY KEY(volume,id)) WITHOUT ROWID;",
        )?;
        Ok(Self {
            conn,
            _lock: lock,
            _dir: anchor,
        })
    }

    fn lookup(&self, files: &[ScannedFile], ids: &[usize], cache: &mut Cache) -> DbResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        let mut query=tx.prepare_cached("SELECT quick,full_hash FROM files WHERE volume=? AND id=?
            AND created=? AND size=? AND mtime=? AND changed=? AND attrs=? AND version=? AND status='valid'
            AND quick IS NOT NULL")?;
        for &i in ids {
            let f = &files[i];
            if !f.eligible_for_copy {
                continue;
            }
            let row = query
                .query_row(
                    params![
                        f.volume,
                        f.file_id,
                        f.created,
                        f.logical_bytes,
                        f.last_write_time,
                        f.change_time,
                        f.attrs,
                        VERSION
                    ],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()?;
            if let Some((quick, full)) = row {
                let valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
                if !valid(&quick) || full.as_deref().is_some_and(|s| !valid(s)) {
                    return Err("摘要格式损坏".into());
                }
                cache.quick.insert(i, quick);
                if let Some(full) = full {
                    cache.full.insert(i, full);
                }
            }
        }
        drop(query);
        tx.commit()?;
        Ok(())
    }

    fn save(
        &self,
        files: &[ScannedFile],
        ids: &[usize],
        cache: &Cache,
        batch: &str,
    ) -> DbResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        let mut write = tx.prepare_cached(
            "INSERT OR REPLACE INTO files
            (volume,id,created,size,mtime,changed,attrs,path,quick,full_hash,version,status,batch)
            VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )?;
        for &i in ids {
            let f = &files[i];
            let quick = cache.quick.get(&i);
            write.execute(params![
                f.volume,
                f.file_id,
                f.created,
                f.logical_bytes,
                f.last_write_time,
                f.change_time,
                f.attrs,
                f.path.to_string_lossy(),
                quick,
                cache.full.get(&i),
                VERSION,
                if quick.is_some() { "valid" } else { "unhashed" },
                batch
            ])?;
        }
        drop(write);
        tx.commit()?;
        Ok(())
    }
}

fn warn(warnings: &mut Vec<String>, e: impl std::fmt::Display) {
    warnings.push(format!(
        "去重索引不可用，未缓存的内容将重新读取，可用 --rebuild-index 重建：{e}"
    ));
}

impl Cache {
    pub fn load(
        roots: &[ScanRoot],
        files: &[ScannedFile],
        mode: IndexMode,
        batch: &str,
        cancel: &CancelToken,
        warnings: &mut Vec<String>,
    ) -> Result<Self> {
        let mut cache = Self::default();
        if mode != IndexMode::Auto {
            return Ok(cache);
        }
        for root in roots {
            cancel.check()?;
            let store = match Store::open(root, mode, batch) {
                Ok(db) => db,
                Err(e) => {
                    warn(warnings, e);
                    continue;
                }
            };
            let ids = indices(files, &root.workspace_id);
            let mut ok = true;
            for group in ids.chunks(BATCH) {
                cancel.check()?;
                if let Err(e) = store.lookup(files, group, &mut cache) {
                    for i in &ids {
                        cache.invalidate(*i);
                    }
                    warn(warnings, e);
                    ok = false;
                    break;
                }
            }
            if ok {
                cache.stores.insert(root.workspace_id.clone(), store);
            }
        }
        Ok(cache)
    }

    pub fn rebuild(
        &mut self,
        roots: &[ScanRoot],
        batch: &str,
        cancel: &CancelToken,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        for root in roots {
            cancel.check()?;
            match Store::open(root, IndexMode::Rebuild, batch) {
                Ok(store) => {
                    self.stores.insert(root.workspace_id.clone(), store);
                }
                Err(e) => warn(warnings, e),
            }
        }
        Ok(())
    }

    pub fn mark(&self, file: &super::DedupFileInfo, valid: bool, warnings: &mut Vec<String>) {
        // 不同长度的文件也可能共享块。没有整文件指纹的记录始终按未哈希处理。
        if let Some(store) = self.stores.get(&file.workspace_id)
            && let Err(e) = store.conn.execute(
                "UPDATE files SET status=CASE WHEN quick IS NULL THEN 'unhashed' ELSE ? END
                 WHERE volume=? AND id=?",
                params![
                    if valid { "valid" } else { "pending" },
                    file.volume,
                    file.file_id
                ],
            )
        {
            warn(warnings, e);
        }
    }

    pub fn invalidate(&mut self, i: usize) {
        self.quick.remove(&i);
        self.full.remove(&i);
    }

    pub fn save(
        &mut self,
        files: &[ScannedFile],
        batch: &str,
        complete: bool,
        cancel: &CancelToken,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let mut failed = Vec::new();
        'roots: for (root, store) in &self.stores {
            for group in indices(files, root).chunks(BATCH) {
                cancel.check()?;
                if let Err(e) = store.save(files, group, self, batch) {
                    warn(warnings, e);
                    failed.push(root.clone());
                    continue 'roots;
                }
            }
            cancel.check()?;
            if complete
                && let Err(e) = store
                    .conn
                    .execute("DELETE FROM files WHERE batch<>?", [batch])
            {
                warn(warnings, e);
            }
        }
        for root in failed {
            self.stores.remove(&root);
        }
        Ok(())
    }
}

fn indices(files: &[ScannedFile], root: &str) -> Vec<usize> {
    files
        .iter()
        .enumerate()
        .filter_map(|(i, f)| (f.workspace_id == root).then_some(i))
        .collect()
}
