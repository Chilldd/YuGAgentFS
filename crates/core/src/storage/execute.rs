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
pub(super) struct Slots<'e>(&'e Engine, pub(super) usize);
impl Drop for Slots<'_> {
    fn drop(&mut self) {
        *self.0.available.lock().unwrap() += self.1;
        self.0.ready.notify_all()
    }
}
impl Engine {
    pub(super) fn reserve(&self, n: usize, cancel: &CancelToken) -> Result<Slots<'_>> {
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
    junctions: Vec<(usize, Owned)>,
    defer_external_junctions: bool,
    counts: Counts,
    cloned_any: bool,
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
        let mut expected_junctions = 0usize;
        for j in &t.junctions {
            if !self.defer_external_junctions || !j.external_to_src {
                expected[j.parent] += 1;
                expected_junctions += 1;
            }
        }
        if self.junctions.len() != expected_junctions {
            return Err(Error::new(
                "VALIDATION_FAILED",
                "validate",
                "Junction 数量不符",
            ));
        }
        for (idx, d) in self.dirs.iter().enumerate() {
            verify_id(d.file(), &d.id)?;
            if names(d.file(), cancel)?.len() != expected[idx] {
                return Err(unsafe_path("暂存目录出现未登记的对象")
                    .stage("validate")
                    .at(&t.dirs[idx].path));
            }
        }
        for (idx, o) in &self.files {
            let item = &t.files[*idx];
            verify_id(o.file(), &o.id)
                .and_then(|_| verify_link_count(o.file(), item.expected_target_links))
                .map_err(|e| e.stage("validate").at(&item.path))?;
            // 严禁目标文件与源文件共享同一文件身份（防止意外跨源硬链接）
            if o.id == item.meta.id {
                return Err(unsafe_path("目标文件与源文件共享身份，拒绝发布")
                    .stage("validate")
                    .at(&item.path));
            }
        }
        for (idx, o) in &self.junctions {
            let j = &t.junctions[*idx];
            let expected_target = t
                .junction_bounds
                .as_ref()
                .map(|b| junction_dst_target(b, &j.target_rel));
            verify_junction(o.file(), &o.id, expected_target.as_deref())
                .map_err(|e| e.stage("validate").at(&j.path))?;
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
        for (_, o) in &mut self.junctions {
            o.file.take();
        }
        for d in self.dirs.iter_mut().skip(1) {
            d.file.take();
        }
    }
    fn cleanup(&mut self, t: &Tree, tmp: &Path) -> Cleanup {
        let mut out = Cleanup::default();
        if self.files.is_empty() && self.dirs.is_empty() && self.junctions.is_empty() {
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
            for (idx, o) in &mut self.junctions {
                let j = &t.junctions[*idx];
                if o.file.is_none() {
                    o.file = Some(reopen_owned(self.dirs[j.parent].file(), leaf(&j.path)?)?);
                }
                verify_junction(o.file(), &o.id, None)?;
                remove(o.file())?;
                o.file.take();
            }
            // 先释放所有目标文件句柄，避免 PreserveInternal 多硬链接组内共享冲突，
            // 同时继续持有目录句柄以固定暂存树结构。
            for (_, o) in &mut self.files {
                o.file.take();
            }
            for (idx, o) in &mut self.files {
                let i = &t.files[*idx];
                let f = match i.parent {
                    Some(p) => reopen_owned(self.dirs[p].file(), leaf(&i.path)?)?,
                    None => reopen_owned(
                        t.target.last(),
                        tmp.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                    )?,
                };
                verify_id(&f, &o.id)?;
                remove(&f)?;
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
fn verify_junction(f: &File, expected_id: &Id, expected_target: Option<&Path>) -> Result<()> {
    if !is_link(f)? || id(f)? != *expected_id {
        return Err(unsafe_path("Junction 对象已被替换，停止操作"));
    }
    if let Some(expected) = expected_target {
        let Some(actual) = read_junction_target(f)? else {
            return Err(unsafe_path("Junction 状态已改变，停止操作"));
        };
        if !clean_local_path_str(&actual)?.eq_ignore_ascii_case(&clean_local_path_str(expected)?) {
            return Err(unsafe_path("Junction 目标已被篡改"));
        }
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
fn create_junction_owned(parent: &File, name: &str, target: &Path) -> Result<Owned> {
    let file = create_junction(parent, name, target)?;
    let id = id(&file).inspect_err(|_| {
        let _ = remove(&file);
    })?;
    Ok(Owned {
        file: Some(file),
        id,
    })
}
fn junction_dst_target(bounds: &JunctionBounds, target_rel: &Path) -> PathBuf {
    if target_rel.as_os_str().is_empty() {
        bounds.dst_path.clone()
    } else {
        bounds.dst_path.join(target_rel)
    }
}
fn open_item(t: &Tree, i: &Item, parents: &[File], src: &Path) -> Result<File> {
    let (parent, name) = match i.parent {
        Some(k) => (&parents[k], leaf(&i.path)?),
        None => (&t.source.nodes[t.source.nodes.len() - 2], leaf(src)?),
    };
    let f = child(parent, name, None, true)?;
    let allow_hl = t.hardlink_policy != HardlinkPolicy::Reject && i.parent.is_some();
    if inspect_with_hardlinks(&f, allow_hl)? != i.meta {
        return Err(changed(&i.path));
    }
    Ok(f)
}
fn open_junction(t: &Tree, j: &Junction, parents: &[File]) -> Result<File> {
    let bounds = t
        .junction_bounds
        .as_ref()
        .ok_or_else(|| unsafe_path("缺少边界配置"))?;
    let f = child(&parents[j.parent], leaf(&j.path)?, None, true)?;
    if inspect_junction(&f)? != j.meta {
        return Err(changed(&j.path));
    }
    let (target_rel, external_to_src) = resolve_junction_target(&f, bounds, &t.source, &j.path)?;
    if target_rel != j.target_rel || external_to_src != j.external_to_src {
        return Err(changed(&j.path));
    }
    Ok(f)
}
pub(super) fn aligned_sparse_ranges(
    ranges: &[(u64, u64)],
    aligned: u64,
    cluster: u64,
) -> Vec<(u64, u64)> {
    if aligned == 0 || cluster == 0 {
        return Vec::new();
    }
    let mut intervals: Vec<(u64, u64)> = Vec::new();
    for &(off, rlen) in ranges {
        if off >= aligned || rlen == 0 {
            continue;
        }
        let end = off.saturating_add(rlen).min(aligned);
        if end <= off {
            continue;
        }
        let s = off - (off % cluster);
        let e = end.div_ceil(cluster) * cluster;
        intervals.push((s, e.min(aligned)));
    }
    intervals.sort_unstable_by_key(|&(s, _)| s);
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (s, e) in intervals {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
            continue;
        }
        merged.push((s, e));
    }
    merged.into_iter().map(|(s, e)| (s, e - s)).collect()
}
pub(super) fn tail_sparse_ranges(ranges: &[(u64, u64)], aligned: u64, len: u64) -> Vec<(u64, u64)> {
    if len <= aligned {
        return Vec::new();
    }
    let mut out = Vec::new();
    for &(off, rlen) in ranges {
        if rlen == 0 {
            continue;
        }
        let end = off.saturating_add(rlen).min(len);
        let s = off.max(aligned);
        if end > s {
            out.push((s, end - s));
        }
    }
    out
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
    fn copy_range(
        &self,
        source: &File,
        dest: &File,
        start: u64,
        len: u64,
        buf: &mut Vec<u8>,
        done: &mut u64,
    ) -> Result<()> {
        let mut src = source;
        let mut dst = dest;
        src.seek(SeekFrom::Start(start))?;
        dst.seek(SeekFrom::Start(start))?;
        let mut copied = 0u64;
        while copied < len {
            self.check()?;
            let n = (len - copied).min(1 << 20) as usize;
            if buf.len() < n {
                buf.resize(n, 0);
            }
            src.read_exact(&mut buf[..n])?;
            let mut offset = 0;
            while offset < n {
                let w = dst.write(&buf[offset..n])?;
                if w == 0 {
                    return Err(Error::new("IO_ERROR", "transfer", "写入未前进"));
                }
                offset += w;
                copied += w as u64;
                *done += w as u64;
            }
        }
        Ok(())
    }
    fn transfer(
        &self,
        source: &File,
        dest: &File,
        i: &Item,
        buf: &mut Vec<u8>,
        done: &mut u64,
    ) -> Result<(u64, u64)> {
        if i.meta.is_sparse() {
            sparse(dest, true)?;
            dest.set_len(i.meta.len)?;
            let mut actual_cloned = 0u64;
            let mut actual_written = 0u64;
            if i.meta.len > 0 {
                let ranges = query_allocated_ranges(source, i.meta.len)?;
                if i.aligned > 0 {
                    let cluster = self.tree.plan.probe.source.cluster_bytes;
                    for (off, rlen) in aligned_sparse_ranges(&ranges, i.aligned, cluster) {
                        let mut pos = off;
                        let end = off + rlen;
                        while pos < end {
                            self.check()?;
                            let n = (end - pos).min(1 << 30);
                            duplicate(source, dest, pos, n)?;
                            actual_cloned += n;
                            pos += n;
                            *done += n;
                        }
                    }
                    if i.meta.len > i.aligned {
                        for (off, rlen) in tail_sparse_ranges(&ranges, i.aligned, i.meta.len) {
                            let before = *done;
                            self.copy_range(source, dest, off, rlen, buf, done)?;
                            actual_written += *done - before;
                        }
                    }
                } else {
                    for (off, rlen) in ranges {
                        let rlen = off.saturating_add(rlen).min(i.meta.len).saturating_sub(off);
                        if rlen > 0 {
                            let before = *done;
                            self.copy_range(source, dest, off, rlen, buf, done)?;
                            actual_written += *done - before;
                        }
                    }
                }
            }
            if inspect_with_hardlinks(
                source,
                self.tree.hardlink_policy != HardlinkPolicy::Reject && i.parent.is_some(),
            )? != i.meta
            {
                return Err(changed(&i.path));
            }
            finish(dest, &i.meta)?;
            return Ok((actual_cloned, actual_written));
        }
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
        if inspect_with_hardlinks(
            source,
            self.tree.hardlink_policy != HardlinkPolicy::Reject && i.parent.is_some(),
        )? != i.meta
        {
            return Err(changed(&i.path));
        }
        finish(dest, &i.meta)?;
        Ok((i.aligned, i.meta.len - i.aligned))
    }
    fn worker(&self) {
        let mut buf = Vec::new();
        while self.check().is_ok() {
            let idx = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(i) = self.tree.files.get(idx) else {
                break;
            };
            // PreserveInternal 模式下的同组从属硬链接在主成员转移完成后统一在目标内部重建。
            if i.hardlink_primary.is_some() {
                continue;
            }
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
                Ok((actual_cloned, actual_written)) => {
                    s.first.get_or_insert(self.start.elapsed().as_millis());
                    s.counts
                        .add_detailed(i.meta.len, actual_cloned, actual_written);
                    s.cloned_any |= actual_cloned > 0;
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
        let out = self.filtered_detailed(include, expected)?;
        Ok((out.plan, out.signature, out.actual))
    }
    pub(crate) fn filtered_detailed(
        self,
        include: impl FnMut(&Path) -> Result<bool>,
        expected: Option<&str>,
    ) -> Result<FilteredTransfer> {
        use sha2::{Digest, Sha256};
        use std::io::Write;
        let start = Instant::now();
        let req = self.normalized()?;
        let tree = req.prepare_filtered(include)?;
        let junctions: Vec<CapturedJunction> = tree
            .junctions
            .iter()
            .map(|j| CapturedJunction {
                path: j.path.to_string_lossy().replace('\\', "/"),
                target_rel: j.target_rel.to_string_lossy().replace('\\', "/"),
                external_to_src: j.external_to_src,
            })
            .collect();
        // 枚举顺序不固定。只排序固定长度的摘要，避免重复保留整棵树的路径文本。
        let mut entries =
            Vec::with_capacity(tree.dirs.len() + tree.files.len() + tree.junctions.len());
        for item in tree.dirs.iter().chain(&tree.files) {
            req.cancel.check()?;
            let mut hash = Sha256::new();
            write!(hash, "{:?}:", item.path)?;
            item.meta.write_signature(&mut hash)?;
            entries.push(hash.finalize());
        }
        for j in &tree.junctions {
            req.cancel.check()?;
            let mut hash = Sha256::new();
            write!(hash, "junction:{:?}:", j.path)?;
            j.meta.write_signature(&mut hash)?;
            write!(hash, ":{:?}", j.target_rel)?;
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
            Ok(FilteredTransfer {
                plan: report.plan,
                signature,
                actual: Some(report.actual),
                junctions,
            })
        } else {
            Ok(FilteredTransfer {
                plan: tree.plan,
                signature,
                actual: None,
                junctions,
            })
        }
    }
    /// 每次独立预检。发布前的失败会等待工作线程退出，再按句柄清理。
    pub fn run(&self) -> Result<Report> {
        let collector = crate::stats::OperationCollector::start("clone");
        let mode_str = match self.mode {
            CloneMode::Clone => "clone",
            CloneMode::CloneOnly => "clone-only",
            CloneMode::Copy => "copy",
            CloneMode::Auto => "auto",
        };
        let res = self.normalized().and_then(|req| req.run_local());
        collector.finish_result(&res, |c, rep| {
            c.set_operation_id(rep.operation_id.clone());
            if let Some(vid) = crate::volume::resolve_canonical_volume_id(&self.dst) {
                c.set_volume_id(vid);
            } else {
                c.set_volume_id(&rep.plan.probe.destination.volume);
            }
            let actual_str = rep.plan.actual_mode.map(|m| match m {
                CloneMode::Clone => "clone",
                CloneMode::CloneOnly => "clone-only",
                CloneMode::Copy => "copy",
                CloneMode::Auto => "auto",
            });
            c.set_modes(Some(mode_str), actual_str.or(Some(mode_str)));
            c.set_clone_flags(
                Some(rep.plan.probe.source.can_clone()),
                Some(rep.actual.cloned > 0 || rep.actual.cloned_bytes > 0),
            );
            c.set_counts(&rep.actual, Some(rep.plan.discovered));
        });
        res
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
        let mut stage = Stage {
            defer_external_junctions: self.defer_external_junctions,
            ..Stage::default()
        };
        let timer = Instant::now();
        let outcome = self.execute(&t, &mut stage, &tmp, start);
        let transfer_ms = timer.elapsed().as_millis();
        let cleanup = if outcome.is_err() {
            match self.check_target(&t) {
                Err(error)
                    if !stage.dirs.is_empty()
                        || !stage.files.is_empty()
                        || !stage.junctions.is_empty() =>
                {
                    Cleanup {
                        attempted: false,
                        errors: vec![error.stage("cleanup")],
                        residual: Some(path),
                    }
                }
                _ => stage.cleanup(&t, &path),
            }
        } else {
            Cleanup::default()
        };
        let c = &mut stage.counts;
        c.unfinished = t
            .plan
            .discovered
            .saturating_sub(c.empty + c.copied + c.cloned + c.mixed + c.failed + c.hardlinked);
        t.plan.published = outcome.is_ok();
        if stage.cloned_any {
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
        if let Some(bounds) = &t.junction_bounds {
            let actual = Chain::open(&bounds.src_path)?;
            if actual.ids != bounds.src_chain.ids {
                return Err(unsafe_path("源边界身份已改变").at(&bounds.src_path));
            }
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
        stage.cloned_any = state.cloned_any;
        stage.first = state.first;
        if let Some(e) = w.error.into_inner().unwrap() {
            return Err(e);
        }
        // 在 PreserveInternal 策略下，为每个闭合硬链接组的从属成员在目标暂存树内部重建硬链接，
        // 既保持目标内别名写入可见性，又保证与源文件完全写隔离。
        if t.hardlink_policy == HardlinkPolicy::PreserveInternal {
            let mut primary_pos: std::collections::HashMap<usize, usize> =
                std::collections::HashMap::new();
            for (pos, (file_idx, _)) in stage.files.iter().enumerate() {
                primary_pos.insert(*file_idx, pos);
            }
            for (idx, item) in t.files.iter().enumerate() {
                let Some(primary_idx) = item.hardlink_primary else {
                    continue;
                };
                self.cancel.check().map_err(|e| e.stage("transfer"))?;
                // 先核验源侧硬链接成员未在扫描后发生变化
                let _src_check = open_item(t, item, &sources, &self.src)
                    .map_err(|e| e.stage("transfer").at(&item.path))?;
                let pos = *primary_pos.get(&primary_idx).ok_or_else(|| {
                    Error::new("INTERNAL_ERROR", "transfer", "缺少目标硬链接主成员句柄")
                        .at(&item.path)
                })?;
                let primary_id = stage.files[pos].1.id.clone();
                let parent_idx = item.parent.ok_or_else(|| {
                    Error::new("INTERNAL_ERROR", "transfer", "硬链接成员缺少父目录").at(&item.path)
                })?;
                let link_name = leaf(&item.path)?;
                create_hardlink_relative(
                    stage.files[pos].1.file(),
                    stage.dirs[parent_idx].file(),
                    link_name,
                )
                .map_err(|e| e.stage("transfer").at(&item.path))?;
                let link_file = open_readonly_verify(stage.dirs[parent_idx].file(), link_name)
                    .map_err(|e| e.stage("transfer").at(&item.path))?;
                if id(&link_file)? != primary_id {
                    drop(link_file);
                    if let Ok(del) = reopen_owned(stage.dirs[parent_idx].file(), link_name) {
                        let _ = remove(&del);
                    }
                    return Err(unsafe_path("重建的内部硬链接身份不匹配")
                        .stage("transfer")
                        .at(&item.path));
                }
                stage.files.push((
                    idx,
                    Owned {
                        file: Some(link_file),
                        id: primary_id,
                    },
                ));
                stage.counts.hardlinked += 1;
            }
        }
        if let Some(bounds) = &t.junction_bounds {
            for (idx, j) in t.junctions.iter().enumerate() {
                self.cancel.check().map_err(|e| e.stage("transfer"))?;
                open_junction(t, j, &sources).map_err(|e| e.stage("transfer").at(&j.path))?;
                if self.defer_external_junctions && j.external_to_src {
                    continue;
                }
                let dst_target = junction_dst_target(bounds, &j.target_rel);
                let owned =
                    create_junction_owned(stage.dirs[j.parent].file(), leaf(&j.path)?, &dst_target)
                        .map_err(|e| e.stage("transfer").at(&j.path))?;
                let res = finish(owned.file(), &j.meta);
                stage.junctions.push((idx, owned));
                res.map_err(|e| e.stage("transfer").at(&j.path))?;
            }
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
        for j in &t.junctions {
            self.cancel.check().map_err(|e| e.stage("validate"))?;
            open_junction(t, j, &sources).map_err(|e| e.stage("validate").at(&j.path))?;
        }
        stage.release_children();
        self.cancel.check().map_err(|e| e.stage("publish"))?;
        publish(stage.root(), t.target.last(), leaf(&self.dst)?)
            .map_err(|e| e.stage("publish").at(&self.dst))
    }
}

/// 在目标边界（工作空间根）下安全重建指向工作区其他目录的延迟 Junction。
pub(crate) fn materialize_workspace_junction(
    ws_root: &Path,
    entry_rel: &str,
    junction_rel: &str,
    target_rel: &str,
    expected_ws_id: &Id,
) -> Result<()> {
    let ws_local = local(ws_root)?;
    let dst_target = if target_rel.is_empty() {
        ws_local.clone()
    } else {
        ws_local.join(target_rel)
    };
    verify_single_target_in_boundary(&ws_local, expected_ws_id, &dst_target)?;

    let link_full = ws_local.join(entry_rel).join(junction_rel);
    let link_parent = link_full
        .parent()
        .ok_or_else(|| unsafe_path("Junction 缺少父目录").at(&link_full))?;
    let mut cursor = ws_local.clone();
    let rel_parent = link_parent
        .strip_prefix(&ws_local)
        .map_err(|_| unsafe_path("Junction 位置越界").at(&link_full))?;
    for part in rel_parent.iter() {
        let seg = part
            .to_str()
            .ok_or_else(|| unsafe_path("目录名编码无效").at(&link_full))?;
        name(seg)?;
        let parent_chain = Chain::open(&cursor)?;
        if !parent_chain.ids.contains(expected_ws_id) {
            return Err(unsafe_path("Junction 父路径逃逸").at(&cursor));
        }
        match child(parent_chain.last(), seg, Some(true), false) {
            Ok(_) => {}
            Err(e) if e.code == "TARGET_EXISTS" => {}
            Err(e) => return Err(e.at(cursor.join(seg))),
        }
        cursor.push(seg);
    }
    let parent_chain = Chain::open(&cursor)?;
    if !parent_chain.ids.contains(expected_ws_id) {
        return Err(unsafe_path("Junction 父路径逃逸").at(&cursor));
    }
    let link_name = leaf(&link_full)?;
    let created = create_junction(parent_chain.last(), link_name, &dst_target)
        .map_err(|e| e.stage("transfer").at(&link_full))?;
    let created_id = id(&created)?;
    verify_junction(&created, &created_id, Some(&dst_target))
        .map_err(|e| e.stage("validate").at(&link_full))
}

fn verify_single_target_in_boundary(
    boundary_local: &Path,
    expected_boundary_id: &Id,
    target_path: &Path,
) -> Result<()> {
    let target_chain = Chain::open(target_path).map_err(|e| {
        if e.code == "SOURCE_NOT_FOUND" {
            unsafe_path("重建后的 Junction 目标在目标工作空间中不存在")
                .stage("validate")
                .at(target_path)
        } else {
            e.stage("validate").at(target_path)
        }
    })?;
    if !target_chain.last().metadata()?.is_dir() {
        return Err(unsafe_path("重建后的 Junction 目标不是目录")
            .stage("validate")
            .at(target_path));
    }
    if !target_chain.ids.contains(expected_boundary_id) {
        return Err(unsafe_path("重建后的 Junction 目标超出目标工作空间边界")
            .stage("validate")
            .at(target_path));
    }
    let bound_chain = Chain::open(boundary_local)?;
    if id(bound_chain.last())? != *expected_boundary_id {
        return Err(unsafe_path("目标工作空间身份已改变")
            .stage("validate")
            .at(boundary_local));
    }
    let bound_final = final_path(bound_chain.last())?;
    let target_final = final_path(target_chain.last())?;
    if relative_within_boundary(&target_final, &bound_final).is_none() {
        return Err(unsafe_path("重建后的 Junction 目标路径逃逸")
            .stage("validate")
            .at(target_path));
    }
    Ok(())
}

/// 在所有缓存条目发布完成后，通过句柄链逐一核验重建后的 Junction 目标均真实位于目标工作空间身份链内。
pub(crate) fn verify_junction_targets_in_boundary(
    dst_boundary: &Path,
    expected_boundary_id: &Id,
    targets_rel: &[String],
) -> Result<()> {
    if targets_rel.is_empty() {
        return Ok(());
    }
    let bound_local = local(dst_boundary)?;
    for rel in targets_rel {
        let target = if rel.is_empty() {
            bound_local.clone()
        } else {
            bound_local.join(rel)
        };
        verify_single_target_in_boundary(&bound_local, expected_boundary_id, &target)?;
    }
    Ok(())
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
        decide(&mut tree.plan, &mut tree.files, false, None);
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

    #[test]
    fn sparse_range_alignment_and_splitting() {
        let c = 4096;
        // 全空洞文件
        assert!(aligned_sparse_ranges(&[], 1024 * 1024, c).is_empty());
        assert!(tail_sparse_ranges(&[], 1024 * 1024, 1024 * 1024 + 500).is_empty());

        // 同簇/相邻簇区间合并
        assert_eq!(
            aligned_sparse_ranges(&[(100, 500), (2000, 3000), (8192, 100)], 16384, c),
            vec![(0, 12288)]
        );

        // 跨越 aligned 边界时正确切分为整簇和尾部
        let len = 8192 + 500;
        let ranges = [(4096, 4096 + 300)];
        assert_eq!(aligned_sparse_ranges(&ranges, 8192, c), vec![(4096, 4096)]);
        assert_eq!(tail_sparse_ranges(&ranges, 8192, len), vec![(8192, 300)]);

        // 尾部纯空洞时不产生尾部拷贝区间
        assert!(tail_sparse_ranges(&[(0, 4096)], 8192, len).is_empty());

        // 仅尾部有数据
        let tail_only = [(8192 + 10, 120)];
        assert!(aligned_sparse_ranges(&tail_only, 8192, c).is_empty());
        assert_eq!(
            tail_sparse_ranges(&tail_only, 8192, len),
            vec![(8192 + 10, 120)]
        );
    }

    #[test]
    fn sparse_clone_path_behavior_on_simulated_refs() {
        use std::io::{Seek, SeekFrom, Write};
        let tmp = tempfile::tempdir().unwrap();
        let e = Engine::new();

        // 1) 纯空洞稀疏文件：模拟 ReFS 克隆路径时无需调用 duplicate，目标保留稀疏且不误报 clone_verified。
        let hole_src = tmp.path().join("all_hole");
        let hole_dst = tmp.path().join("all_hole_dst");
        let f = std::fs::File::create_new(&hole_src).unwrap();
        sparse(&f, true).unwrap();
        f.set_len(256 * 1024).unwrap();
        drop(f);

        let req = e.clone_path(&hole_src, &hole_dst).mode(CloneMode::Auto);
        let mut tree = req.prepare().unwrap();
        if tree.plan.probe.source.file_system != "NTFS" {
            return;
        }
        tree.plan.probe.source.file_system = "ReFS".into();
        tree.plan.probe.source.block_refcounting = true;
        tree.plan.probe.clone_unavailable = None;
        tree.plan.planned = Counts::default();
        tree.plan.warnings.clear();
        decide(&mut tree.plan, &mut tree.files, false, None);
        // 纯空洞稀疏文件无可共享整簇，Auto 模式应按 Copy 路径保留稀疏属性且不虚报克隆字节。
        assert_eq!(tree.plan.actual_mode, Some(CloneMode::Copy));
        assert_eq!(tree.plan.planned.cloned_bytes, 0);
        assert_eq!(tree.plan.planned.written_bytes, 0);
        assert_eq!(tree.plan.planned.sparse_hole_bytes, 256 * 1024);
        let report = req.run_prepared(tree, Instant::now()).unwrap();
        assert!(report.plan.published);
        assert_eq!(report.actual.logical_bytes, 256 * 1024);
        assert_eq!(report.actual.cloned_bytes, 0);
        assert_eq!(report.actual.written_bytes, 0);
        assert_eq!(report.actual.sparse_hole_bytes, 256 * 1024);
        assert_eq!(report.plan.probe.clone_verified, None);
        let dst_file = std::fs::File::open(&hole_dst).unwrap();
        assert_ne!(basic(&dst_file).unwrap().FileAttributes & 0x0200, 0);
        assert!(
            query_allocated_ranges(&dst_file, 256 * 1024)
                .unwrap()
                .is_empty()
        );
        drop(dst_file);

        // 2) 含已分配区间的稀疏文件：在模拟 ReFS (实际 NTFS) 上应触发 duplicate 并以 CLONE_FAILED 失败，绝不静默降级。
        let data_src = tmp.path().join("sparse_data");
        let data_dst = tmp.path().join("sparse_data_dst");
        let mut f = std::fs::File::create_new(&data_src).unwrap();
        sparse(&f, true).unwrap();
        f.seek(SeekFrom::Start(256 * 1024)).unwrap();
        f.write_all(&[0xABu8; 4096]).unwrap();
        f.set_len(512 * 1024).unwrap();
        drop(f);

        let req = e.clone_path(&data_src, &data_dst).mode(CloneMode::Auto);
        let mut tree = req.prepare().unwrap();
        tree.plan.probe.source.file_system = "ReFS".into();
        tree.plan.probe.source.block_refcounting = true;
        tree.plan.probe.clone_unavailable = None;
        tree.plan.planned = Counts::default();
        tree.plan.warnings.clear();
        decide(&mut tree.plan, &mut tree.files, false, None);
        let err = req.run_prepared(tree, Instant::now()).unwrap_err();
        assert_eq!(err.code, "CLONE_FAILED");
        assert!(!data_dst.exists());
    }

    #[test]
    fn internal_junctions_capture_rebuild_security_and_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let src_ws = tmp.path().join("ws-src");
        let dst_ws = tmp.path().join("ws-dst");
        let outside = tmp.path().join("ws-src2"); // 与 ws-src 前缀相近的外部兄弟目录，测试防前缀绕过
        std::fs::create_dir_all(src_ws.join("node_modules/.pnpm/pkg-a@1.0.0/node_modules/pkg-a"))
            .unwrap();
        std::fs::create_dir_all(src_ws.join("node_modules/.pnpm/pkg-b@1.0.0/node_modules/pkg-b"))
            .unwrap();
        std::fs::create_dir_all(src_ws.join("apps/ui")).unwrap();
        std::fs::create_dir_all(dst_ws.join("apps/ui")).unwrap();
        std::fs::create_dir_all(outside.join("secret")).unwrap();

        std::fs::write(
            src_ws.join("node_modules/.pnpm/pkg-a@1.0.0/node_modules/pkg-a/index.js"),
            "module.exports = 'a';",
        )
        .unwrap();
        std::fs::write(
            src_ws.join("node_modules/.pnpm/pkg-b@1.0.0/node_modules/pkg-b/index.js"),
            "module.exports = 'b';",
        )
        .unwrap();
        std::fs::write(src_ws.join("apps/ui/marker.txt"), "src-ui").unwrap();
        std::fs::write(dst_ws.join("apps/ui/marker.txt"), "dst-ui").unwrap();
        std::fs::write(outside.join("secret/data.txt"), "outside-secret").unwrap();

        let mk_junc = |parent_dir: &Path, name: &str, target: &Path| {
            let p = Chain::open(parent_dir).unwrap();
            let f = create_junction(p.last(), name, target).unwrap();
            drop(f);
        };
        // 树内 Junction + 跨兄弟包 Junction（位于 boundary 内）
        mk_junc(
            &src_ws.join("node_modules"),
            "pkg-a",
            &src_ws.join("node_modules/.pnpm/pkg-a@1.0.0/node_modules/pkg-a"),
        );
        mk_junc(
            &src_ws.join("node_modules/.pnpm/pkg-a@1.0.0/node_modules"),
            "pkg-b",
            &src_ws.join("node_modules/.pnpm/pkg-b@1.0.0/node_modules/pkg-b"),
        );
        mk_junc(&src_ws.join("node_modules"), "ui", &src_ws.join("apps/ui"));

        let e = Engine::new();
        let src_nm = src_ws.join("node_modules");
        let dst_nm = dst_ws.join("node_modules");

        // 1) 未开启 internal_junctions 时默认拒绝
        assert_eq!(
            e.clone_path(&src_nm, &dst_nm)
                .mode(CloneMode::Copy)
                .run()
                .unwrap_err()
                .code,
            "PATH_UNSAFE"
        );

        // 2) 开启 internal_junctions 后预览签名检测目标篡改
        let (_, sig, _) = e
            .clone_path(&src_nm, &dst_nm)
            .mode(CloneMode::Copy)
            .internal_junctions(src_ws.clone(), dst_ws.clone())
            .filtered(|_| Ok(true), None)
            .unwrap();
        // 替换 pkg-a Junction 指向 pkg-b，签名必须变化
        std::fs::remove_dir(src_nm.join("pkg-a")).unwrap();
        mk_junc(
            &src_nm,
            "pkg-a",
            &src_ws.join("node_modules/.pnpm/pkg-b@1.0.0/node_modules/pkg-b"),
        );
        assert_eq!(
            e.clone_path(&src_nm, &dst_nm)
                .mode(CloneMode::Copy)
                .internal_junctions(src_ws.clone(), dst_ws.clone())
                .filtered(|_| Ok(true), Some(&sig))
                .unwrap_err()
                .code,
            "SOURCE_CHANGED"
        );
        // 恢复原指向
        std::fs::remove_dir(src_nm.join("pkg-a")).unwrap();
        mk_junc(
            &src_nm,
            "pkg-a",
            &src_ws.join("node_modules/.pnpm/pkg-a@1.0.0/node_modules/pkg-a"),
        );

        // 3) 逃逸边界（前缀相近的外部目录 ws-src2）必须拒绝
        mk_junc(&src_nm, "escape", &outside.join("secret"));
        assert_eq!(
            e.clone_path(&src_nm, &dst_nm)
                .mode(CloneMode::Copy)
                .internal_junctions(src_ws.clone(), dst_ws.clone())
                .run()
                .unwrap_err()
                .code,
            "PATH_UNSAFE"
        );
        std::fs::remove_dir(src_nm.join("escape")).unwrap();

        // 4) 指向不存在目标或指向普通文件的 Junction 必须拒绝
        mk_junc(&src_nm, "dangling", &src_ws.join("nonexistent"));
        assert_eq!(
            e.clone_path(&src_nm, &dst_nm)
                .mode(CloneMode::Copy)
                .internal_junctions(src_ws.clone(), dst_ws.clone())
                .run()
                .unwrap_err()
                .code,
            "PATH_UNSAFE"
        );
        std::fs::remove_dir(src_nm.join("dangling")).unwrap();

        mk_junc(&src_nm, "to-file", &src_ws.join("apps/ui/marker.txt"));
        assert_eq!(
            e.clone_path(&src_nm, &dst_nm)
                .mode(CloneMode::Copy)
                .internal_junctions(src_ws.clone(), dst_ws.clone())
                .run()
                .unwrap_err()
                .code,
            "PATH_UNSAFE"
        );
        std::fs::remove_dir(src_nm.join("to-file")).unwrap();

        // 5) 符号链接即使开启 internal_junctions 也必须拒绝（若当前环境有创建权限）
        let sym = src_nm.join("sym-dir");
        if std::os::windows::fs::symlink_dir(src_ws.join("apps/ui"), &sym).is_ok() {
            assert_eq!(
                e.clone_path(&src_nm, &dst_nm)
                    .mode(CloneMode::Copy)
                    .internal_junctions(src_ws.clone(), dst_ws.clone())
                    .run()
                    .unwrap_err()
                    .code,
                "UNSUPPORTED_FILE"
            );
            std::fs::remove_dir(&sym).unwrap();
        }
        let sym_file = src_nm.join("sym-file");
        if std::os::windows::fs::symlink_file(src_ws.join("apps/ui/marker.txt"), &sym_file).is_ok()
        {
            assert_eq!(
                e.clone_path(&src_nm, &dst_nm)
                    .mode(CloneMode::Copy)
                    .internal_junctions(src_ws.clone(), dst_ws.clone())
                    .run()
                    .unwrap_err()
                    .code,
                "UNSUPPORTED_FILE"
            );
            std::fs::remove_file(&sym_file).unwrap();
        }

        // 6) 在 publish 阶段取消：已建好的 Junction 必须被安全清理，且不影响目标目录 apps/ui 内容
        let token = CancelToken::default();
        let err = e
            .clone_path(&src_nm, &dst_nm)
            .mode(CloneMode::Copy)
            .internal_junctions(src_ws.clone(), dst_ws.clone())
            .cancel_token(token.clone())
            .on_progress(|p| {
                if p.stage == "publish" {
                    token.cancel();
                }
            })
            .run()
            .unwrap_err();
        assert_eq!(err.code, "CANCELLED");
        assert!(err.data.as_ref().unwrap()["cleanup"]["residual"].is_null());
        assert!(!dst_nm.exists());
        assert_eq!(
            std::fs::read_to_string(dst_ws.join("apps/ui/marker.txt")).unwrap(),
            "dst-ui"
        );

        // 7) 模拟发布重命名失败（在 publish 回调抢占目标名），测试释放子句柄后重开并清理 Junction
        let err = e
            .clone_path(&src_nm, &dst_nm)
            .mode(CloneMode::Copy)
            .internal_junctions(src_ws.clone(), dst_ws.clone())
            .on_progress(|p| {
                if p.stage == "publish" {
                    let _ = std::fs::create_dir(&dst_nm);
                }
            })
            .run()
            .unwrap_err();
        assert_eq!(err.code, "TARGET_EXISTS", "{err:?}");
        assert!(err.data.as_ref().unwrap()["cleanup"]["residual"].is_null());
        assert_eq!(
            std::fs::read_to_string(dst_ws.join("apps/ui/marker.txt")).unwrap(),
            "dst-ui"
        );
        std::fs::remove_dir(&dst_nm).unwrap();

        // 8) 正常重建后删除源工作空间，目标树内及跨兄弟包 Junction 均指向 dst_ws 且完整可读
        let report = e
            .clone_path(&src_nm, &dst_nm)
            .mode(CloneMode::Copy)
            .internal_junctions(src_ws.clone(), dst_ws.clone())
            .run()
            .unwrap();
        assert!(report.plan.published);
        assert_eq!(report.actual.copied, 2);

        // 核对目标 Junction 真实目标位于 dst_ws 内
        let dst_nm_chain = Chain::open(&dst_nm).unwrap();
        let ui_junc = child(dst_nm_chain.last(), "ui", None, true).unwrap();
        let ui_target = read_junction_target(&ui_junc).unwrap().unwrap();
        assert!(
            clean_local_path_str(&ui_target)
                .unwrap()
                .eq_ignore_ascii_case(&clean_local_path_str(&dst_ws.join("apps/ui")).unwrap())
        );
        drop(ui_junc);

        // 先删源树（需先移除源内 Junction 再 remove_dir_all，避免意外跟随）
        std::fs::remove_dir(src_nm.join("pkg-a")).unwrap();
        std::fs::remove_dir(src_nm.join(".pnpm/pkg-a@1.0.0/node_modules/pkg-b")).unwrap();
        std::fs::remove_dir(src_nm.join("ui")).unwrap();
        std::fs::remove_dir_all(&src_ws).unwrap();
        assert!(!src_ws.exists());

        assert_eq!(
            std::fs::read_to_string(dst_nm.join("pkg-a/index.js")).unwrap(),
            "module.exports = 'a';"
        );
        let pkg_a_real = std::fs::canonicalize(dst_nm.join("pkg-a")).unwrap();
        assert_eq!(
            std::fs::read_to_string(pkg_a_real.parent().unwrap().join("pkg-b/index.js")).unwrap(),
            "module.exports = 'b';"
        );
        assert_eq!(
            std::fs::read_to_string(dst_nm.join(".pnpm/pkg-a@1.0.0/node_modules/pkg-b/index.js"))
                .unwrap(),
            "module.exports = 'b';"
        );
        assert_eq!(
            std::fs::read_to_string(dst_nm.join("ui/marker.txt")).unwrap(),
            "dst-ui"
        );

        // 清理目标 Junction，确保 tempdir 可安全回收
        std::fs::remove_dir(dst_nm.join("pkg-a")).unwrap();
        std::fs::remove_dir(dst_nm.join(".pnpm/pkg-a@1.0.0/node_modules/pkg-b")).unwrap();
        std::fs::remove_dir(dst_nm.join("ui")).unwrap();
    }

    #[test]
    fn internal_hardlinks_closure_isolation_toctou_and_legacy_signature() {
        use std::fs;
        use windows::Win32::Storage::FileSystem::{
            FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
        };

        fn link_count(p: &Path) -> u32 {
            let f = File::open(p).unwrap();
            let mut st = FILE_STANDARD_INFO::default();
            unsafe {
                GetFileInformationByHandleEx(
                    windows::Win32::Foundation::HANDLE(
                        std::os::windows::io::AsRawHandle::as_raw_handle(&f),
                    ),
                    FileStandardInfo,
                    (&mut st as *mut FILE_STANDARD_INFO).cast(),
                    size_of_val(&st) as u32,
                )
                .unwrap();
            }
            st.NumberOfLinks
        }

        // 1) 验证单链接 Meta 签名与旧版 Debug 格式字节级一致（防止破坏既有 Baseline）。
        let sample_meta = Meta {
            id: Id(42, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]),
            dir: false,
            len: 100,
            attrs: 32,
            mtime: 10,
            change: 20,
            nlinks: 1,
        };
        let mut sig_buf = Vec::new();
        sample_meta.write_signature(&mut sig_buf).unwrap();
        assert_eq!(
            String::from_utf8(sig_buf).unwrap(),
            "Meta { id: Id(42, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]), dir: false, len: 100, attrs: 32, mtime: 10, change: 20 }"
        );

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("target");
        fs::create_dir_all(src.join("release/deps")).unwrap();
        let dep_bin = src.join("release/deps/app-hash.exe");
        let top_bin = src.join("release/app.exe");
        let tri_a = src.join("release/deps/tri-a.rlib");
        let tri_b = src.join("release/tri-b.rlib");
        let tri_c = src.join("tri-c.rlib");
        fs::write(&dep_bin, vec![0x5Au8; 8192]).unwrap();
        fs::hard_link(&dep_bin, &top_bin).unwrap();
        fs::write(&tri_a, vec![0x7Cu8; 4096]).unwrap();
        fs::hard_link(&tri_a, &tri_b).unwrap();
        fs::hard_link(&tri_a, &tri_c).unwrap();
        assert_eq!(link_count(&dep_bin), 2);
        assert_eq!(link_count(&tri_a), 3);

        let e = Engine::new();

        // 2) 默认独立 clone（未开启 allow_internal_hardlinks）在 plan 和 run 均拒绝树内硬链接。
        let denied = tmp.path().join("denied-default");
        assert_eq!(
            e.clone_path(&src, &denied)
                .mode(CloneMode::Auto)
                .plan()
                .unwrap_err()
                .code,
            "UNSUPPORTED_FILE"
        );
        assert_eq!(
            e.clone_path(&src, &denied)
                .mode(CloneMode::Auto)
                .run()
                .unwrap_err()
                .code,
            "UNSUPPORTED_FILE"
        );
        assert!(!denied.exists());

        // 3) 单文件作为传输根且 nlinks > 1 时，即使开启 allow_internal_hardlinks 也必须拒绝。
        let single_dst = tmp.path().join("single-file-dst");
        assert_eq!(
            e.clone_path(&top_bin, &single_dst)
                .mode(CloneMode::Auto)
                .allow_internal_hardlinks()
                .plan()
                .unwrap_err()
                .code,
            "UNSUPPORTED_FILE"
        );

        // 4) 仅扫描子目录（release/deps 缺失外层 app.exe）必须因未闭环拒绝。
        let sub_dst = tmp.path().join("sub-only");
        assert_eq!(
            e.clone_path(src.join("release/deps"), &sub_dst)
                .mode(CloneMode::Auto)
                .allow_internal_hardlinks()
                .plan()
                .unwrap_err()
                .code,
            "UNSUPPORTED_FILE"
        );

        // 5) 过滤排掉一对硬链接中的某一个，未闭环必须拒绝。
        let filtered_dst = tmp.path().join("partial-excluded");
        let err = e
            .clone_path(&src, &filtered_dst)
            .mode(CloneMode::Auto)
            .allow_internal_hardlinks()
            .filtered(|rel| Ok(rel != Path::new("release/app.exe")), None)
            .err()
            .unwrap();
        assert_eq!(err.code, "UNSUPPORTED_FILE");

        // 6) 树内闭环（2 链接 + 3 链接跨子目录）在开启开关后成功拆分为独立单链接副本。
        let dst = tmp.path().join("ok-split");
        let (plan, sig, _) = e
            .clone_path(&src, &dst)
            .mode(CloneMode::Auto)
            .allow_internal_hardlinks()
            .filtered(|_| Ok(true), None)
            .unwrap();
        assert_eq!(plan.discovered, 5);
        let (actual_plan, _, actual) = e
            .clone_path(&src, &dst)
            .mode(CloneMode::Auto)
            .allow_internal_hardlinks()
            .filtered(|_| Ok(true), Some(&sig))
            .unwrap();
        assert!(actual_plan.published);
        assert_eq!(actual.unwrap().logical_bytes, 2 * 8192 + 3 * 4096);

        let dst_dep = dst.join("release/deps/app-hash.exe");
        let dst_top = dst.join("release/app.exe");
        assert_eq!(link_count(&dst_dep), 1);
        assert_eq!(link_count(&dst_top), 1);
        assert_eq!(link_count(&dst.join("tri-c.rlib")), 1);
        let id_src = id(&File::open(&dep_bin).unwrap()).unwrap();
        let id_dst_dep = id(&File::open(&dst_dep).unwrap()).unwrap();
        let id_dst_top = id(&File::open(&dst_top).unwrap()).unwrap();
        assert_ne!(id_dst_dep, id_dst_top);
        assert_ne!(id_dst_dep, id_src);

        // 改写其中一个目标文件，不影响同组另一个目标文件及源文件。
        fs::write(&dst_top, b"mutated").unwrap();
        assert_eq!(fs::read(&dst_dep).unwrap(), vec![0x5Au8; 8192]);
        assert_eq!(fs::read(&dep_bin).unwrap(), vec![0x5Au8; 8192]);

        // 7) 扫描后新增树外硬链接（nlinks 2->3）时，带旧签名执行必须失败且不发布目标。
        let ext_link = tmp.path().join("outside-link.exe");
        fs::hard_link(&dep_bin, &ext_link).unwrap();
        let toctou_dst = tmp.path().join("toctou-added");
        let err = e
            .clone_path(&src, &toctou_dst)
            .mode(CloneMode::Auto)
            .allow_internal_hardlinks()
            .filtered(|_| Ok(true), Some(&sig))
            .err()
            .unwrap();
        assert!(
            matches!(err.code, "UNSUPPORTED_FILE" | "SOURCE_CHANGED"),
            "{err:?}"
        );
        assert!(!toctou_dst.exists());
        fs::remove_file(&ext_link).unwrap();

        // 8) 扫描后删除一个内部硬链接（nlinks 2->1），带旧签名执行必须因签名/元数据变化失败。
        fs::remove_file(&top_bin).unwrap();
        let toctou_del = tmp.path().join("toctou-removed");
        let err = e
            .clone_path(&src, &toctou_del)
            .mode(CloneMode::Auto)
            .allow_internal_hardlinks()
            .filtered(|_| Ok(true), Some(&sig))
            .err()
            .unwrap();
        assert_eq!(err.code, "SOURCE_CHANGED");
        assert!(!toctou_del.exists());
    }
}
