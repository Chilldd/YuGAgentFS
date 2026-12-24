mod execute;
pub(crate) mod platform;
use crate::{Error, Result, unsafe_path};
pub use execute::{Cleanup, Report};
use platform::*;
use serde::Serialize;
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub volume: String,
    pub file_system: String,
    pub cluster_bytes: u64,
    pub block_refcounting: bool,
    pub free_bytes: Option<u64>,
}
impl Capabilities {
    pub fn can_clone(&self) -> bool {
        self.file_system == "ReFS" && self.block_refcounting
    }
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Probe {
    pub source: Capabilities,
    pub destination: Capabilities,
    pub same_volume: bool,
    pub source_type: &'static str,
    pub clone_verified: Option<bool>,
    pub clone_unavailable: Option<Error>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CloneMode {
    #[default]
    Clone,
    CloneOnly,
    Copy,
    Auto,
}
#[derive(Default, Clone, Debug)]
pub struct CancelToken(Arc<AtomicBool>);
impl CancelToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release)
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    pub(crate) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::new("CANCELLED", "scan", "操作已取消"))
        } else {
            Ok(())
        }
    }
}
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub empty: u64,
    pub cloned: u64,
    pub mixed: u64,
    pub copied: u64,
    pub failed: u64,
    pub skipped: u64,
    pub unfinished: u64,
    pub logical_bytes: u64,
    pub cloned_bytes: u64,
    pub written_bytes: u64,
    pub partial_bytes: u64,
}
impl Counts {
    fn add(&mut self, len: u64, aligned: u64) {
        self.logical_bytes += len;
        self.cloned_bytes += aligned;
        self.written_bytes += len - aligned;
        match (aligned, len - aligned) {
            (0, 0) => self.empty += 1,
            (0, _) => self.copied += 1,
            (_, 0) => self.cloned += 1,
            _ => self.mixed += 1,
        }
    }
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub probe: Probe,
    pub requested_mode: CloneMode,
    pub actual_mode: Option<CloneMode>,
    pub backend: &'static str,
    pub published: bool,
    pub scan_complete: bool,
    pub discovered: u64,
    pub directories: u64,
    pub planned: Counts,
    pub blockers: Vec<Error>,
    pub warnings: Vec<String>,
    pub scan_ms: u128,
    pub plan_bytes: usize,
}
#[derive(Debug, PartialEq)]
struct Meta {
    id: Id,
    dir: bool,
    len: u64,
    attrs: u32,
    mtime: i64,
    change: i64,
}
struct Item {
    path: PathBuf,
    meta: Meta,
    parent: Option<usize>,
    aligned: u64,
}
struct Tree {
    source: Chain,
    target: Chain,
    dirs: Vec<Item>,
    files: Vec<Item>,
    plan: Plan,
}
#[derive(Default)]
pub struct EngineBuilder {
    threads: Option<usize>,
}
impl EngineBuilder {
    pub fn threads(mut self, n: usize) -> Self {
        self.threads = Some(n);
        self
    }
    pub fn build(self) -> Result<Engine> {
        let threads = self
            .threads
            .unwrap_or(8)
            .min(std::thread::available_parallelism().map_or(1, usize::from));
        if threads == 0 {
            return Err(Error::new(
                "INVALID_ARGUMENT",
                "arguments",
                "线程上限必须大于零",
            ));
        }
        Ok(Engine {
            threads,
            available: Mutex::new(threads),
            ready: Condvar::new(),
        })
    }
}
pub struct Engine {
    threads: usize,
    available: Mutex<usize>,
    ready: Condvar,
}
impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}
#[derive(Debug, Clone, Copy)]
pub struct Progress {
    pub stage: &'static str,
    pub files: u64,
}
type Callback<'a> = Arc<dyn Fn(Progress) + Send + Sync + 'a>;
#[derive(Clone)]
pub struct Request<'a> {
    engine: &'a Engine,
    src: PathBuf,
    dst: PathBuf,
    mode: CloneMode,
    cancel: CancelToken,
    callback: Option<Callback<'a>>,
}
impl Engine {
    pub fn new() -> Self {
        Self::builder().build().expect("默认线程数为正")
    }
    pub fn builder() -> EngineBuilder {
        EngineBuilder::default()
    }
    pub fn thread_limit(&self) -> usize {
        self.threads
    }
    pub fn clone_path(&self, src: impl AsRef<Path>, dst: impl AsRef<Path>) -> Request<'_> {
        Request {
            engine: self,
            src: src.as_ref().into(),
            dst: dst.as_ref().into(),
            mode: CloneMode::Clone,
            cancel: CancelToken::default(),
            callback: None,
        }
    }
    pub fn probe(&self, a: impl AsRef<Path>, b: impl AsRef<Path>) -> Result<Probe> {
        Ok(self.clone_path(a, b).roots()?.2)
    }
    pub fn inspect_volume(&self, p: impl AsRef<Path>) -> Result<Capabilities> {
        capabilities(Chain::open(&local(p.as_ref())?)?.last())
    }
}
fn leaf(p: &Path) -> Result<&str> {
    p.file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| unsafe_path("必须指定非根路径"))
}
impl<'a> Request<'a> {
    pub fn mode(mut self, m: CloneMode) -> Self {
        self.mode = m;
        self
    }
    pub fn cancel_token(mut self, c: CancelToken) -> Self {
        self.cancel = c;
        self
    }
    /// 可能在复制线程回调，回调应尽快返回，不要同步等待同一引擎的其他操作。
    pub fn on_progress(mut self, f: impl Fn(Progress) + Send + Sync + 'a) -> Self {
        self.callback = Some(Arc::new(f));
        self
    }
    fn notify(&self, stage: &'static str, files: u64) -> Result<()> {
        if let Some(cb) = &self.callback {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cb(Progress { stage, files })
            }))
            .map_err(|_| Error::new("INTERNAL_ERROR", stage, "进度回调异常"))?
        }
        self.cancel.check().map_err(|e| e.stage(stage))
    }
    fn roots(&self) -> Result<(Chain, Chain, Probe)> {
        let src = local(&self.src)?;
        let dst = local(&self.dst)?;

        let n = leaf(&dst)?;
        let source = Chain::open(&src)?;
        let target = Chain::open(dst.parent().ok_or_else(|| unsafe_path("目标缺少父目录"))?)?;
        if !target.last().metadata()?.is_dir() {
            return Err(unsafe_path("目标父路径不是目录"));
        }
        if target.ids.contains(source.ids.last().unwrap()) {
            return Err(unsafe_path("目标嵌套在源中").at(dst));
        }
        if let Ok(f) = child(target.last(), n, None, false)
            && source.ids.contains(&id(&f)?)
        {
            return Err(unsafe_path("同一对象或目标为源祖先").at(dst));
        }
        absent(target.last(), n).map_err(|e| e.at(&dst))?;
        let a = capabilities(source.last())?;
        let b = capabilities(target.last())?;
        let same_volume = a.volume.eq_ignore_ascii_case(&b.volume);
        let clone_unavailable = if !same_volume {
            Some(Error::new("VOLUME_MISMATCH", "probe", "源与目标跨卷"))
        } else if !a.can_clone() {
            Some(Error::new(
                "CLONE_UNSUPPORTED",
                "probe",
                "源卷不支持 ReFS 块克隆",
            ))
        } else {
            None
        };
        let probe = Probe {
            same_volume,
            clone_unavailable,
            source: a,
            destination: b,
            source_type: if source.last().metadata()?.is_dir() {
                "directory"
            } else {
                "file"
            },
            clone_verified: None,
        };
        Ok((source, target, probe))
    }
    /// 只读预览。计划不授权后续写入。
    pub fn plan(&self) -> Result<Plan> {
        Ok(self.normalized()?.prepare()?.plan)
    }
    fn normalized(&self) -> Result<Self> {
        Ok(Self {
            src: local(&self.src)?,
            dst: local(&self.dst)?,
            ..self.clone()
        })
    }
    fn prepare(&self) -> Result<Tree> {
        self.prepare_filtered(|_| Ok(true))
    }
    fn prepare_filtered(&self, include: impl FnMut(&Path) -> Result<bool>) -> Result<Tree> {
        self.notify("probe", 0)?;
        let (source, target, probe) = self.roots()?;
        if self.src.file_name().is_none()
            || self
                .src
                .file_name()
                .is_some_and(|s| s.eq_ignore_ascii_case(crate::MOUNT_NAME))
        {
            return Err(unsafe_path("不允许克隆整个卷根"));
        }
        let mut tree = Tree {
            source,
            target,
            dirs: vec![],
            files: vec![],
            plan: Plan {
                probe,
                requested_mode: self.mode,
                actual_mode: None,
                backend: "none",
                published: false,
                scan_complete: false,
                discovered: 0,
                directories: 0,
                planned: Counts::default(),
                blockers: vec![],
                warnings: vec![],
                scan_ms: 0,
                plan_bytes: 0,
            },
        };
        let t = Instant::now();
        let result = self.scan(&mut tree, include);
        let p = &mut tree.plan;
        p.scan_ms = t.elapsed().as_millis();
        p.plan_bytes = (tree.files.capacity() + tree.dirs.capacity()) * size_of::<Item>()
            + tree
                .files
                .iter()
                .chain(&tree.dirs)
                .map(|i| i.path.capacity())
                .sum::<usize>();
        if let Err(mut e) = result {
            p.planned.unfinished = p.discovered;
            e.data = Some(Box::new(serde_json::json!(p)));
            return Err(e);
        }
        p.scan_complete = true;
        decide(p, &mut tree.files);
        if let Some(mut e) = p.blockers.first().cloned() {
            e.data = Some(Box::new(serde_json::json!(p)));
            return Err(e);
        }
        Ok(tree)
    }
    fn scan(&self, tree: &mut Tree, mut include: impl FnMut(&Path) -> Result<bool>) -> Result<()> {
        self.notify("scan", 0)?;
        let parent = &tree.source.nodes[tree.source.nodes.len() - 2];
        let root = child(parent, leaf(&self.src)?, None, true)?;
        if id(&root)? != *tree.source.ids.last().unwrap() {
            return Err(changed(&self.src));
        }
        let mut stack = vec![(PathBuf::new(), None, root)];
        while let Some((path, parent, f)) = stack.pop() {
            self.cancel.check()?;
            let meta = inspect(&f).map_err(|e| {
                e.at(if path.as_os_str().is_empty() {
                    &self.src
                } else {
                    &path
                })
                .stage("scan")
            })?;
            let item = Item {
                path: path.clone(),
                meta,
                parent,
                aligned: 0,
            };
            if item.meta.dir {
                let idx = tree.dirs.len();
                tree.dirs.push(item);
                tree.plan.directories += 1;
                for n in names(&f, &self.cancel)? {
                    self.cancel.check()?;
                    let rel = path.join(&n);
                    if !include(&rel)? {
                        continue;
                    }
                    let file = child(&f, &n, None, true).map_err(|e| e.at(&rel).stage("scan"))?;
                    if file.metadata()?.is_dir() {
                        stack.push((rel, Some(idx), file))
                    } else {
                        let meta = inspect(&file).map_err(|e| e.at(&rel).stage("scan"))?;
                        tree.files.push(Item {
                            path: rel,
                            meta,
                            parent: Some(idx),
                            aligned: 0,
                        });
                        tree.plan.discovered += 1;
                        if tree.plan.discovered.is_multiple_of(128) {
                            self.notify("scan", tree.plan.discovered)?
                        }
                    }
                }
            } else {
                tree.files.push(item);
                tree.plan.discovered += 1
            }
        }
        self.notify("plan", tree.plan.discovered)
    }
}
fn changed(p: &Path) -> Error {
    Error::new("SOURCE_CHANGED", "validate", "对象身份或元数据已改变").at(p)
}
fn decide(p: &mut Plan, files: &mut [Item]) {
    let c = p.probe.source.cluster_bytes;
    let mode = p.requested_mode;
    let has_data = files.iter().any(|i| i.meta.len > 0);
    if !has_data {
        p.planned.empty = files.len() as u64;
        return;
    }
    let reason = if let Some(err) = &p.probe.clone_unavailable {
        Some((err.code, err.message.as_str()))
    } else if !files.iter().any(|i| i.meta.len >= c) {
        Some(("CLONE_UNSUPPORTED", "没有可共享的整簇"))
    } else {
        None
    };
    let copy = mode == CloneMode::Copy || mode == CloneMode::Auto && reason.is_some();
    if mode != CloneMode::Copy
        && let Some((code, msg)) = reason
    {
        if copy {
            p.warnings.push(format!("{msg}，整批改用 Copy"))
        } else {
            p.blockers.push(Error::new(code, "plan", msg))
        }
    }
    for i in files {
        let len = i.meta.len;
        i.aligned = if copy || p.probe.clone_unavailable.is_some() {
            0
        } else {
            len - len % c
        };
        if mode == CloneMode::CloneOnly && len != i.aligned {
            p.blockers.push(
                Error::new(
                    "CLONE_UNSUPPORTED",
                    "plan",
                    format!("需要读写 {} 字节", len - i.aligned),
                )
                .at(&i.path),
            )
        }
        p.planned.add(len, i.aligned)
    }
    if p.blockers.is_empty() {
        p.actual_mode = Some(if copy {
            CloneMode::Copy
        } else if mode == CloneMode::CloneOnly {
            mode
        } else {
            CloneMode::Clone
        });
        p.backend = if copy { "copy" } else { "refs" }
    }
}
