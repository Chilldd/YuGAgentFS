use super::*;
use std::{
    io::{Read, Seek, SeekFrom, Write},
    sync::atomic::AtomicUsize,
    thread,
    time::Duration,
};
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Cleanup {
    pub attempted: bool,
    pub errors: Vec<Error>,
    pub residual: Option<PathBuf>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub operation_id: String,
    #[serde(flatten)]
    pub plan: Plan,
    pub actual: Counts,
    pub cleanup: Cleanup,
    pub workers: usize,
    pub first_item_ms: Option<u128>,
    pub transfer_ms: u128,
    pub total_ms: u128,
}
struct Slots<'e>(&'e Engine, usize);
impl Drop for Slots<'_> {
    fn drop(&mut self) {
        *self.0.available.lock().unwrap() += self.1;
        self.0.ready.notify_all()
    }
}
impl Engine {
    fn reserve(&self, n: usize, cancel: &CancelToken) -> Result<Slots<'_>> {
        let mut free = self.available.lock().unwrap();
        while n > 0 && *free == 0 {
            cancel.check()?;
            free = self
                .ready
                .wait_timeout(free, Duration::from_millis(50))
                .unwrap()
                .0;
        }
        let count = n.min(*free);
        *free -= count;
        Ok(Slots(self, count))
    }
}
struct Owned {
    file: Option<File>,
    id: Id,
}
impl Owned {
    fn file(&self) -> &File {
        self.file.as_ref().expect("发布前持有句柄")
    }
}
#[derive(Default)]
struct Stage {
    dirs: Vec<Owned>,
    files: Vec<(usize, Owned)>,
    counts: Counts,
    first: Option<u128>,
    workers: usize,
}
impl Stage {
    fn root(&self) -> &File {
        if self.dirs.is_empty() {
            self.files[0].1.file()
        } else {
            self.dirs[0].file()
        }
    }
    fn validate_contents(&self, t: &Tree, cancel: &CancelToken) -> Result<()> {
        // 新建项均仍由不共享删除的句柄固定，额外目录项说明外部进程写入了暂存区。
        let mut expected = vec![0; self.dirs.len()];
        for item in t.dirs.iter().chain(&t.files) {
            if let Some(p) = item.parent {
                expected[p] += 1
            }
        }
        for (idx, d) in self.dirs.iter().enumerate() {
            verify_id(d.file(), &d.id)?;
            if names(d.file(), cancel)?.len() != expected[idx] {
                return Err(unsafe_path("暂存目录出现未登记的对象")
                    .stage("validate")
                    .at(&t.dirs[idx].path));
            }
        }
        Ok(())
    }
    fn release_children(&mut self) {
        if self.dirs.is_empty() {
            return;
        }
        for (_, o) in &mut self.files {
            o.file.take();
        }
        for d in self.dirs.iter_mut().skip(1) {
            d.file.take();
        }
    }
    fn cleanup(&mut self, t: &Tree, tmp: &Path) -> Cleanup {
        let mut out = Cleanup::default();
        if self.files.is_empty() && self.dirs.is_empty() {
            return out;
        }
        out.attempted = true;
        // 只有重命名失败时需要重新打开。逐级核对归属，任何未知对象都保留。
        let result = (|| -> Result<()> {
            for idx in 1..self.dirs.len() {
                let i = &t.dirs[idx];
                if self.dirs[idx].file.is_none() {
                    let f = reopen_owned(self.dirs[i.parent.unwrap()].file(), leaf(&i.path)?)?;
                    verify_id(&f, &self.dirs[idx].id)?;
                    self.dirs[idx].file = Some(f)
                }
            }
            for (idx, o) in &mut self.files {
                let i = &t.files[*idx];
                if o.file.is_none() {
                    o.file = Some(reopen_owned(
                        self.dirs[i.parent.unwrap()].file(),
                        leaf(&i.path)?,
                    )?)
                }
                verify_id(o.file(), &o.id)?;
                remove(o.file())?;
                o.file.take();
            }
            for d in self.dirs.iter_mut().rev() {
                verify_id(d.file(), &d.id)?;
                remove(d.file())?;
                d.file.take();
            }
            Ok(())
        })();
        if let Err(e) = result {
            out.residual = Some(tmp.into());
            out.errors.push(e.stage("cleanup").at(tmp))
        }
        out
    }
}
fn verify_id(f: &File, expected: &Id) -> Result<()> {
    reject_link(f)?;
    if id(f)? != *expected {
        return Err(unsafe_path("对象已被替换，停止操作"));
    }
    Ok(())
}
fn create(parent: &File, name: &str, dir: bool) -> Result<Owned> {
    let file = child(parent, name, Some(dir), false)?;
    let id = id(&file).inspect_err(|_| {
        let _ = remove(&file);
    })?;
    Ok(Owned {
        file: Some(file),
        id,
    })
}
fn open_item(t: &Tree, i: &Item, parents: &[File], src: &Path) -> Result<File> {
    let (parent, name) = match i.parent {
        Some(k) => (&parents[k], leaf(&i.path)?),
        None => (&t.source.nodes[t.source.nodes.len() - 2], leaf(src)?),
    };
    let f = child(parent, name, None, true)?;
    if inspect(&f)? != i.meta {
        return Err(changed(&i.path));
    }
    Ok(f)
}
struct Workers<'a, 'b> {
    req: &'a Request<'b>,
    tree: &'a Tree,
    src: &'a [File],
    dst: &'a [Owned],
    tmp: &'a str,
    next: AtomicUsize,
    stop: AtomicBool,
    start: Instant,
    state: Mutex<Stage>,
    error: Mutex<Option<Error>>,
}
impl Workers<'_, '_> {
    fn fail(&self, e: Error) {
        self.stop.store(true, Ordering::Release);
        self.error.lock().unwrap().get_or_insert(e);
    }
    fn check(&self) -> Result<()> {
        if self.stop.load(Ordering::Acquire) {
            return Err(Error::new("CANCELLED", "transfer", "其他任务已停止"));
        }
        self.req.cancel.check().map_err(|e| e.stage("transfer"))
    }
    fn transfer(
        &self,
        source: &File,
        dest: &File,
        i: &Item,
        buf: &mut Vec<u8>,
        done: &mut u64,
    ) -> Result<()> {
        let mut src = source;
        let mut dst = dest;
        if i.aligned > 0 {
            sparse(dest, true)?;
            dest.set_len(i.meta.len)?;
            while *done < i.aligned {
                self.check()?;
                let n = (i.aligned - *done).min(1 << 30);
                duplicate(source, dest, *done, n)?;
                *done += n;
            }
            src.seek(SeekFrom::Start(*done))?;
            dst.seek(SeekFrom::Start(*done))?;
        }
        while *done < i.meta.len {
            self.check()?;
            let n = (i.meta.len - *done).min(1 << 20) as usize;
            if buf.len() < n {
                buf.resize(n, 0)
            }
            src.read_exact(&mut buf[..n])?;
            let mut offset = 0;
            while offset < n {
                let w = dst.write(&buf[offset..n])?;
                if w == 0 {
                    return Err(Error::new("IO_ERROR", "transfer", "写入未前进"));
                }
                offset += w;
                *done += w as u64;
            }
        }
        if i.aligned > 0 {
            sparse(dest, false)?
        }
        if inspect(source)? != i.meta {
            return Err(changed(&i.path));
        }
        finish(dest, &i.meta)
    }
    fn worker(&self) {
        let mut buf = Vec::new();
        while self.check().is_ok() {
            let idx = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(i) = self.tree.files.get(idx) else {
                break;
            };
            let mut done = 0;
            let mut owned = None;
            let res = (|| {
                let source = open_item(self.tree, i, self.src, &self.req.src)?;
                let (parent, n) = match i.parent {
                    Some(k) => (self.dst[k].file(), leaf(&i.path)?),
                    None => (self.tree.target.last(), self.tmp),
                };
                let output = owned.insert(create(parent, n, false)?);
                self.transfer(&source, output.file(), i, &mut buf, &mut done)
            })();
            let mut s = self.state.lock().unwrap();
            if let Some(o) = owned {
                s.files.push((idx, o))
            }
            match res {
                Ok(()) => {
                    s.first.get_or_insert(self.start.elapsed().as_millis());
                    s.counts.add(i.meta.len, i.aligned);
                    let n = s.files.len() as u64;
                    drop(s);
                    if (n == 1 || n.is_multiple_of(128))
                        && let Err(e) = self.req.notify("transfer", n)
                    {
                        self.fail(e);
                        break;
                    }
                }
                Err(e) => {
                    s.counts.partial_bytes += done;
                    if e.code != "CANCELLED" {
                        s.counts.failed += 1
                    }
                    self.fail(e.stage("transfer").at(if i.parent.is_some() {
                        &i.path
                    } else {
                        &self.req.src
                    }));
                    break;
                }
            }
        }
    }
}
impl Request<'_> {
    pub(crate) fn filtered(
        self,
        include: impl FnMut(&Path) -> Result<bool>,
        expected: Option<&str>,
    ) -> Result<(Plan, String, Option<Counts>)> {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        let start = Instant::now();
        let req = self.normalized()?;
        let tree = req.prepare_filtered(include)?;
        // 枚举顺序不固定。只排序固定长度的摘要，避免重复保留整棵树的路径文本。
        let mut entries = Vec::with_capacity(tree.dirs.len() + tree.files.len());
        for item in tree.dirs.iter().chain(&tree.files) {
            req.cancel.check()?;
            let mut hash = Sha256::new();
            write!(hash, "{:?}:{:?}", item.path, item.meta)?;
            entries.push(hash.finalize());
        }
        entries.sort_unstable();
        let mut hash = Sha256::new();
        for entry in entries {
            hash.update(entry);
        }
        let signature = format!("{:x}", hash.finalize());
        if let Some(expected) = expected {
            if expected != signature {
                return Err(changed(&req.src));
            }
            let report = req.run_prepared(tree, start)?;
            Ok((report.plan, signature, Some(report.actual)))
        } else {
            Ok((tree.plan, signature, None))
        }
    }
    /// 每次独立预检。发布前的失败会等待工作线程退出，再按句柄清理。
    pub fn run(&self) -> Result<Report> {
        self.normalized()?.run_local()
    }
    fn run_local(&self) -> Result<Report> {
        let start = Instant::now();
        let tree = self.prepare()?;
        self.run_prepared(tree, start)
    }
    fn run_prepared(&self, mut t: Tree, start: Instant) -> Result<Report> {
        let op = crate::operation_id();
        let tmp = format!(".yugfs-{op}");
        let path = local(&self.dst)?.with_file_name(&tmp);
        let mut stage = Stage::default();
        let timer = Instant::now();
        let outcome = self.execute(&t, &mut stage, &tmp, start);
        let transfer_ms = timer.elapsed().as_millis();
        let cleanup = if outcome.is_err() {
            match self.check_target(&t) {
                Err(error) if !stage.dirs.is_empty() || !stage.files.is_empty() => Cleanup {
                    attempted: false,
                    errors: vec![error.stage("cleanup")],
                    residual: Some(path),
                },
                _ => stage.cleanup(&t, &path),
            }
        } else {
            Cleanup::default()
        };
        let c = &mut stage.counts;
        c.unfinished = t.plan.discovered - c.empty - c.copied - c.cloned - c.mixed - c.failed;
        t.plan.published = outcome.is_ok();
        if c.cloned_bytes > 0 {
            t.plan.probe.clone_verified = Some(true)
        }
        let report = Report {
            operation_id: op,
            plan: t.plan,
            actual: stage.counts,
            cleanup,
            workers: stage.workers,
            first_item_ms: stage.first,
            transfer_ms,
            total_ms: start.elapsed().as_millis(),
        };
        if let Err(mut e) = outcome {
            e.data = Some(Box::new(serde_json::json!(report)));
            return Err(e);
        }
        let _ = self.notify("completed", report.plan.discovered);
        Ok(report)
    }
    fn check_target(&self, t: &Tree) -> Result<()> {
        let parent = self
            .dst
            .parent()
            .ok_or_else(|| unsafe_path("缺少目标父目录"))?;
        let actual = Chain::open(parent)?;
        if actual.ids != t.target.ids
            || capabilities(actual.last())?.volume != t.plan.probe.destination.volume
        {
            return Err(unsafe_path("目标父目录或卷已变化").at(parent));
        }
        Ok(())
    }
    fn check_roots(&self, t: &Tree) -> Result<()> {
        let (s, d, probe) = self.roots()?;
        if s.ids != t.source.ids
            || d.ids != t.target.ids
            || probe.source.volume != t.plan.probe.source.volume
            || probe.destination.volume != t.plan.probe.destination.volume
        {
            return Err(unsafe_path("路径身份改变"));
        }
        Ok(())
    }
    fn execute(&self, t: &Tree, stage: &mut Stage, tmp: &str, start: Instant) -> Result<()> {
        self.notify("transfer", 0)?;
        self.check_roots(t)?;
        let mut sources = vec![];
        for i in &t.dirs {
            self.cancel.check().map_err(|e| e.stage("transfer"))?;
            sources.push(open_item(t, i, &sources, &self.src)?);
            let (parent, n) = match i.parent {
                Some(k) => (stage.dirs[k].file(), leaf(&i.path)?),
                None => (t.target.last(), tmp),
            };
            stage
                .dirs
                .push(create(parent, n, true).map_err(|e| e.stage("transfer").at(&i.path))?);
        }
        let slots = self
            .engine
            .reserve(t.files.len(), &self.cancel)
            .map_err(|e| e.stage("transfer"))?;
        stage.workers = slots.1;
        let w = Workers {
            req: self,
            tree: t,
            src: &sources,
            dst: &stage.dirs,
            tmp,
            next: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
            start,
            state: Mutex::default(),
            error: Mutex::default(),
        };
        thread::scope(|scope| {
            let mut joins = vec![];
            for _ in 0..slots.1 {
                match thread::Builder::new().spawn_scoped(scope, || w.worker()) {
                    Ok(j) => joins.push(j),
                    Err(e) => {
                        w.fail(Error::from(e).stage("transfer"));
                        break;
                    }
                }
            }
            for j in joins {
                if j.join().is_err() {
                    w.fail(Error::new("INTERNAL_ERROR", "transfer", "复制线程异常"))
                }
            }
        });
        drop(slots);
        let state = w.state.into_inner().unwrap();
        stage.files = state.files;
        stage.counts = state.counts;
        stage.first = state.first;
        if let Some(e) = w.error.into_inner().unwrap() {
            return Err(e);
        }
        self.notify("validate", stage.files.len() as u64)?;
        if stage.files.len() != t.files.len()
            || stage.counts.logical_bytes != t.plan.planned.logical_bytes
        {
            return Err(Error::new(
                "VALIDATION_FAILED",
                "validate",
                "文件数或字节数不符",
            ));
        }
        for (idx, i) in t.dirs.iter().enumerate().rev() {
            if inspect(&sources[idx])? != i.meta {
                return Err(changed(&i.path));
            }
            finish(stage.dirs[idx].file(), &i.meta)?;
        }
        self.notify("publish", t.plan.discovered)?;
        self.check_roots(t)?;
        stage.validate_contents(t, &self.cancel)?;
        for i in &t.files {
            self.cancel.check().map_err(|e| e.stage("validate"))?;
            open_item(t, i, &sources, &self.src).map_err(|e| e.stage("validate").at(&i.path))?;
        }
        stage.release_children();
        self.cancel.check().map_err(|e| e.stage("publish"))?;
        publish(stage.root(), t.target.last(), leaf(&self.dst)?)
            .map_err(|e| e.stage("publish").at(&self.dst))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn execution_failure_never_restarts_as_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("source");
        let dst = tmp.path().join("out");
        std::fs::write(&src, [9u8; 8192]).unwrap();
        let e = Engine::new();
        let req = e.clone_path(&src, &dst).mode(CloneMode::Auto);
        let mut tree = req.prepare().unwrap();
        // 模拟预检支持、执行卷不支持。仅在 NTFS 测试夹具上发出真正的克隆请求。
        if tree.plan.probe.source.file_system != "NTFS" {
            return;
        }
        tree.plan.probe.source.file_system = "ReFS".into();
        tree.plan.probe.source.block_refcounting = true;
        tree.plan.probe.clone_unavailable = None;
        tree.plan.planned = Counts::default();
        tree.plan.warnings.clear();
        decide(&mut tree.plan, &mut tree.files);
        assert_eq!(tree.plan.actual_mode, Some(CloneMode::Clone));
        let err = req.run_prepared(tree, Instant::now()).unwrap_err();
        assert_eq!(err.code, "CLONE_FAILED");
        assert!(err.os_code.is_some());
        let report = err.data.unwrap();
        assert_eq!(report["actual"]["failed"], 1);
        assert_eq!(report["actual"]["writtenBytes"], 0);
        assert_eq!(report["published"], false);
        assert_eq!(tmp.path().read_dir().unwrap().count(), 1)
    }
    #[test]
    fn shared_slots_and_cancellation() {
        let engine = Engine::new();
        let limit = engine.thread_limit();
        assert!(limit <= 8);
        let cancel = CancelToken::default();
        let all = engine.reserve(20, &cancel).unwrap();
        assert_eq!(all.1, limit);
        thread::scope(|scope| {
            let blocked = scope.spawn(|| engine.reserve(1, &cancel).err().unwrap().code);
            cancel.cancel();
            assert_eq!(blocked.join().unwrap(), "CANCELLED");
        });
        drop(all);
        assert_eq!(
            engine.reserve(20, &CancelToken::default()).unwrap().1,
            limit
        );
    }
}
