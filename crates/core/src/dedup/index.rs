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
use rusqlite::{Connection, params};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    time::Duration,
};

type DbResult<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const VERSION: i64 = 1;

#[derive(Default)]
pub(super) struct Cache {
    pub quick: HashMap<usize, String>,
    pub full: HashMap<usize, String>,
    stores: HashMap<String, Store>,
    /// 本轮从索引加载时已与磁盘一致的行快照，用于保存阶段只写脏记录。
    loaded: HashMap<usize, LoadedRow>,
    /// 索引库中已不在本轮扫描结果内的旧主键，仅在扫描完整时删除。
    stale: HashMap<String, Vec<(String, String)>>,
}

struct LoadedRow {
    path_matches: bool,
    has_quick: bool,
    has_full: bool,
    status_valid: bool,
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
        // WAL 模式下只读查询可绕过外部写锁；显式探测一次写锁，确保外部独占数据库时立即回退。
        conn.execute_batch(
            "PRAGMA trusted_schema=OFF;
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA cache_size=-2048;
            CREATE TABLE IF NOT EXISTS files(
            volume TEXT, id TEXT, created INTEGER, size INTEGER, mtime INTEGER, changed INTEGER,
            attrs INTEGER, path TEXT, quick TEXT, full_hash TEXT, version INTEGER,
            status TEXT, batch TEXT, PRIMARY KEY(volume,id)) WITHOUT ROWID;
            BEGIN IMMEDIATE; ROLLBACK;",
        )?;
        Ok(Self {
            conn,
            _lock: lock,
            _dir: anchor,
        })
    }

    /// 一次顺序扫表完成本根全部文件的缓存命中、脏状态判断与过期主键采集。
    fn load_root(
        &self,
        files: &[ScannedFile],
        ids: &[usize],
        cache: &mut Cache,
        root_id: &str,
        cancel: &CancelToken,
    ) -> DbResult<()> {
        let mut by_key: HashMap<(&str, &str), usize> = HashMap::with_capacity(ids.len());
        for &i in ids {
            let f = &files[i];
            by_key.insert((f.volume.as_str(), f.file_id.as_str()), i);
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut stmt = tx.prepare_cached(
            "SELECT volume,id,created,size,mtime,changed,attrs,path,quick,full_hash,version,status
             FROM files",
        )?;
        let mut rows = stmt.query([])?;
        let mut stale = Vec::new();
        let mut checked = 0usize;
        while let Some(r) = rows.next()? {
            checked += 1;
            if checked.is_multiple_of(256) {
                cancel.check()?;
            }
            let volume: String = r.get(0)?;
            let id: String = r.get(1)?;
            let Some(&i) = by_key.get(&(volume.as_str(), id.as_str())) else {
                stale.push((volume, id));
                continue;
            };
            let f = &files[i];
            let created: i64 = r.get(2)?;
            let size: u64 = r.get(3)?;
            let mtime: i64 = r.get(4)?;
            let changed: i64 = r.get(5)?;
            let attrs: u32 = r.get(6)?;
            let db_path: String = r.get(7)?;
            let quick: Option<String> = r.get(8)?;
            let full: Option<String> = r.get(9)?;
            let version: i64 = r.get(10)?;
            let status: String = r.get(11)?;

            let meta_matches = created == f.created
                && size == f.logical_bytes
                && mtime == f.last_write_time
                && changed == f.change_time
                && attrs == f.attrs
                && version == VERSION;
            let status_valid = status == "valid";
            if f.eligible_for_copy && meta_matches && status_valid {
                if let Some(q) = quick {
                    let valid = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
                    if !valid(&q) || full.as_deref().is_some_and(|s| !valid(s)) {
                        return Err("摘要格式损坏".into());
                    }
                    let has_full = full.is_some();
                    cache.quick.insert(i, q);
                    if let Some(fh) = full {
                        cache.full.insert(i, fh);
                    }
                    cache.loaded.insert(
                        i,
                        LoadedRow {
                            path_matches: db_path == f.path.to_string_lossy(),
                            has_quick: true,
                            has_full,
                            status_valid: true,
                        },
                    );
                }
            } else if meta_matches && status == "unhashed" && quick.is_none() && full.is_none() {
                cache.loaded.insert(
                    i,
                    LoadedRow {
                        path_matches: db_path == f.path.to_string_lossy(),
                        has_quick: false,
                        has_full: false,
                        status_valid: false,
                    },
                );
            }
        }
        drop(rows);
        drop(stmt);
        tx.commit()?;
        if !stale.is_empty() {
            cache.stale.insert(root_id.to_owned(), stale);
        }
        Ok(())
    }

    fn save_changes(
        &self,
        files: &[ScannedFile],
        dirty: &[usize],
        stale: &[(String, String)],
        cache: &Cache,
        batch: &str,
        cancel: &CancelToken,
    ) -> DbResult<()> {
        if dirty.is_empty() && stale.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        if !dirty.is_empty() {
            let mut write = tx.prepare_cached(
                "INSERT OR REPLACE INTO files
                (volume,id,created,size,mtime,changed,attrs,path,quick,full_hash,version,status,batch)
                VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
            )?;
            for (n, &i) in dirty.iter().enumerate() {
                if n.is_multiple_of(256) {
                    cancel.check()?;
                }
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
        }
        if !stale.is_empty() {
            let mut del = tx.prepare_cached("DELETE FROM files WHERE volume=? AND id=?")?;
            for (n, (volume, id)) in stale.iter().enumerate() {
                if n.is_multiple_of(256) {
                    cancel.check()?;
                }
                del.execute(params![volume, id])?;
            }
        }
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
            if let Err(e) = store.load_root(files, &ids, &mut cache, &root.workspace_id, cancel) {
                cancel.check()?;
                for &i in &ids {
                    cache.invalidate(i);
                }
                cache.stale.remove(&root.workspace_id);
                warn(warnings, e);
                continue;
            }
            cache.stores.insert(root.workspace_id.clone(), store);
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
        self.loaded.clear();
        self.stale.clear();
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
        if let Some(store) = self.stores.get(&file.workspace_id) {
            let res = store
                .conn
                .prepare_cached(
                    "UPDATE files SET status=CASE WHEN quick IS NULL THEN 'unhashed' ELSE ? END
                     WHERE volume=? AND id=?",
                )
                .and_then(|mut stmt| {
                    stmt.execute(params![
                        if valid { "valid" } else { "pending" },
                        file.volume,
                        file.file_id
                    ])
                });
            if let Err(e) = res {
                warn(warnings, e);
            }
        }
    }

    pub fn invalidate(&mut self, i: usize) {
        self.quick.remove(&i);
        self.full.remove(&i);
        self.loaded.remove(&i);
    }

    pub fn save(
        &mut self,
        files: &[ScannedFile],
        batch: &str,
        complete: bool,
        cancel: &CancelToken,
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let mut by_root: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, f) in files.iter().enumerate() {
            if self.stores.contains_key(&f.workspace_id) {
                by_root.entry(f.workspace_id.as_str()).or_default().push(i);
            }
        }
        let mut failed = HashSet::new();
        for (root, store) in &self.stores {
            cancel.check()?;
            let ids = by_root.get(root.as_str()).map(Vec::as_slice).unwrap_or(&[]);
            let dirty: Vec<usize> = ids.iter().copied().filter(|&i| !self.is_clean(i)).collect();
            let stale: &[(String, String)] = if complete {
                self.stale.get(root).map(Vec::as_slice).unwrap_or(&[])
            } else {
                &[]
            };
            if let Err(e) = store.save_changes(files, &dirty, stale, self, batch, cancel) {
                cancel.check()?;
                warn(warnings, e);
                failed.insert(root.clone());
            }
        }
        for root in failed {
            self.stores.remove(&root);
        }
        Ok(())
    }

    fn is_clean(&self, i: usize) -> bool {
        let Some(row) = self.loaded.get(&i) else {
            return false;
        };
        let has_quick = self.quick.contains_key(&i);
        let has_full = self.full.contains_key(&i);
        row.path_matches
            && row.has_quick == has_quick
            && row.has_full == has_full
            && row.status_valid == has_quick
    }
}

fn indices(files: &[ScannedFile], root: &str) -> Vec<usize> {
    files
        .iter()
        .enumerate()
        .filter_map(|(i, f)| (f.workspace_id == root).then_some(i))
        .collect()
}
