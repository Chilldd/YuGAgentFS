mod batch;
mod execute;
pub(crate) mod path_identity;
pub(crate) mod platform;
use crate::{Error, Result, unsafe_path};
pub use batch::{BatchEntry, BatchEntryKind, BatchOptions, BatchPlan, BatchReport, SkipDetail};
pub(crate) use batch::{
    BatchExecutionContext, OnBeforePublishBatchCallback, OnBeforePublishCallback,
    OnPublishedBatchCallback, OnPublishedCallback, OnStagingCreatedCallback, PublishedFileProof,
    SourceFileProof,
};
pub use execute::{Cleanup, Report};
pub(crate) use execute::{materialize_workspace_junction, verify_junction_targets_in_boundary};
use platform::*;
/// Phase 0 故障注入专用：同卷区间块克隆（可由源与目标不同偏移），保留既有错误码与语义。
/// 仅作为内部故障注入测试的受控入口，不作为正式可写 API 对外暴露。
#[cfg(feature = "fault-injection")]
pub fn duplicate_range(
    src: &File,
    dst: &File,
    src_offset: u64,
    dst_offset: u64,
    len: u64,
) -> Result<()> {
    platform::duplicate_range(src, dst, src_offset, dst_offset, len)
}
use serde::{Deserialize, Serialize};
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CloneMode {
    #[default]
    Clone,
    CloneOnly,
    Copy,
    Auto,
}

/// 通用闭合硬链接处理策略（与具体技术栈解耦）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum HardlinkPolicy {
    /// 默认拒绝多硬链接文件（保持独立 `clone` CLI 既有严格语义）。
    #[default]
    Reject,
    /// 校验树内闭合后，将各别名拆分为独立 COW/复制文件。
    SplitInternal,
    /// 校验树内闭合后，主成员 COW/复制到目标新文件，同组其余成员在目标内重建硬链接
    /// （优先保持原始文件别名语义，同时确保源与目标之间完全写隔离）。
    PreserveInternal,
}
#[derive(Default, Clone, Debug)]
pub struct CancelToken(Arc<AtomicBool>, Option<std::time::Instant>);
impl CancelToken {
    pub(crate) fn with_timeout(&self, timeout: Option<std::time::Duration>) -> Self {
        Self(
            self.0.clone(),
            timeout.and_then(|t| std::time::Instant::now().checked_add(t)),
        )
    }
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release)
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    pub(crate) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::new("CANCELLED", "scan", "操作已取消"))
        } else if self
            .1
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            Err(Error::new("TIMEOUT", "dedup", "去重超时，剩余范围未处理"))
        } else {
            Ok(())
        }
    }
}
fn is_zero(v: &u64) -> bool {
    *v == 0
}
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    #[serde(default)]
    pub empty: u64,
    #[serde(default)]
    pub cloned: u64,
    #[serde(default)]
    pub mixed: u64,
    #[serde(default)]
    pub copied: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub hardlinked: u64,
    #[serde(default)]
    pub failed: u64,
    #[serde(default)]
    pub skipped: u64,
    #[serde(default)]
    pub unfinished: u64,
    #[serde(default)]
    pub logical_bytes: u64,
    #[serde(default)]
    pub cloned_bytes: u64,
    #[serde(default)]
    pub written_bytes: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub sparse_hole_bytes: u64,
    #[serde(default)]
    pub partial_bytes: u64,
}
impl Counts {
    pub(crate) fn add_detailed(&mut self, len: u64, cloned: u64, written: u64) {
        let transferred = cloned.saturating_add(written).min(len);
        self.logical_bytes += len;
        self.cloned_bytes += cloned;
        self.written_bytes += written;
        self.sparse_hole_bytes += len.saturating_sub(transferred);
        match (cloned, written) {
            (0, 0) => self.empty += 1,
            (0, _) => self.copied += 1,
            (_, 0) => self.cloned += 1,
            _ => self.mixed += 1,
        }
    }
    pub(crate) fn merge(&mut self, other: &Counts) {
        self.empty += other.empty;
        self.cloned += other.cloned;
        self.mixed += other.mixed;
        self.copied += other.copied;
        self.hardlinked += other.hardlinked;
        self.failed += other.failed;
        self.skipped += other.skipped;
        self.unfinished += other.unfinished;
        self.logical_bytes += other.logical_bytes;
        self.cloned_bytes += other.cloned_bytes;
        self.written_bytes += other.written_bytes;
        self.sparse_hole_bytes += other.sparse_hole_bytes;
        self.partial_bytes += other.partial_bytes;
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
#[derive(Debug, PartialEq, Clone)]
pub(crate) struct Meta {
    pub(crate) id: Id,
    pub(crate) dir: bool,
    pub(crate) len: u64,
    pub(crate) attrs: u32,
    pub(crate) mtime: i64,
    pub(crate) change: i64,
    pub(crate) nlinks: u32,
}
impl Meta {
    fn is_sparse(&self) -> bool {
        self.attrs & 0x0200 != 0
    }
    /// 生成与既有单链接 Baseline 字节级兼容的签名表示；
    /// 仅在源普通文件包含多硬链接（`nlinks > 1`）时附加链接数编码。
    fn write_signature(&self, w: &mut impl std::io::Write) -> std::io::Result<()> {
        struct LegacyMeta<'a>(&'a Meta);
        impl std::fmt::Debug for LegacyMeta<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct("Meta")
                    .field("id", &self.0.id)
                    .field("dir", &self.0.dir)
                    .field("len", &self.0.len)
                    .field("attrs", &self.0.attrs)
                    .field("mtime", &self.0.mtime)
                    .field("change", &self.0.change)
                    .finish()
            }
        }
        if !self.dir && self.nlinks > 1 {
            write!(w, "{:?}:nlinks={}", LegacyMeta(self), self.nlinks)
        } else {
            write!(w, "{:?}", LegacyMeta(self))
        }
    }
}
struct Item {
    path: PathBuf,
    meta: Meta,
    parent: Option<usize>,
    aligned: u64,
    sparse_ranges: Vec<(u64, u64)>,
    /// 仅在 `HardlinkPolicy::PreserveInternal` 时对同组非首个成员指向主成员在 `tree.files` 中的索引。
    hardlink_primary: Option<usize>,
    /// 目标文件在验证阶段期望的硬链接数（普通文件与 `SplitInternal` 为 1，`PreserveInternal` 为组内链接数）。
    expected_target_links: u32,
}
impl Item {
    fn planned_clone_bytes(&self, cluster: u64) -> u64 {
        let len = self.meta.len;
        if len < cluster || cluster == 0 {
            return 0;
        }
        let aligned = len - len % cluster;
        if self.meta.is_sparse() {
            execute::aligned_sparse_ranges(&self.sparse_ranges, aligned, cluster)
                .into_iter()
                .map(|(_, l)| l)
                .sum()
        } else {
            aligned
        }
    }
    fn planned_copy_bytes(&self) -> u64 {
        if self.meta.is_sparse() {
            self.sparse_ranges
                .iter()
                .map(|(off, rlen)| {
                    off.saturating_add(*rlen)
                        .min(self.meta.len)
                        .saturating_sub(*off)
                })
                .sum()
        } else {
            self.meta.len
        }
    }
    fn planned_tail_bytes(&self, aligned: u64) -> u64 {
        if self.meta.len <= aligned {
            return 0;
        }
        if self.meta.is_sparse() {
            execute::tail_sparse_ranges(&self.sparse_ranges, aligned, self.meta.len)
                .into_iter()
                .map(|(_, l)| l)
                .sum()
        } else {
            self.meta.len - aligned
        }
    }
}
struct Junction {
    path: PathBuf,
    meta: Meta,
    parent: usize,
    target_rel: PathBuf,
    external_to_src: bool,
}
#[derive(Clone, Debug)]
pub(crate) struct CapturedJunction {
    pub path: String,
    pub target_rel: String,
    pub external_to_src: bool,
}
pub(crate) struct FilteredTransfer {
    pub plan: Plan,
    pub signature: String,
    pub actual: Option<Counts>,
    pub junctions: Vec<CapturedJunction>,
}
struct JunctionBounds {
    src_chain: Chain,
    src_final: String,
    src_path: PathBuf,
    dst_path: PathBuf,
}
struct Tree {
    source: Chain,
    target: Chain,
    dirs: Vec<Item>,
    files: Vec<Item>,
    junctions: Vec<Junction>,
    junction_bounds: Option<JunctionBounds>,
    hardlink_policy: HardlinkPolicy,
    allow_small_file_copy: bool,
    min_clone_bytes: Option<u64>,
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
    junction_bounds: Option<(PathBuf, PathBuf)>,
    defer_external_junctions: bool,
    hardlink_policy: HardlinkPolicy,
    allow_small_file_copy: bool,
    min_clone_bytes: Option<u64>,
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
            junction_bounds: None,
            defer_external_junctions: false,
            hardlink_policy: HardlinkPolicy::Reject,
            allow_small_file_copy: false,
            min_clone_bytes: None,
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
    pub(crate) fn internal_junctions(
        mut self,
        src_boundary: PathBuf,
        dst_boundary: PathBuf,
    ) -> Self {
        self.junction_bounds = Some((src_boundary, dst_boundary));
        self
    }
    pub(crate) fn defer_external_junctions(mut self) -> Self {
        self.defer_external_junctions = true;
        self
    }
    /// 仅限受控缓存通道（如旧 Cargo/NSH `target`）启用：允许缓存树内闭环的多硬链接文件在目标侧按写时复制拆分为独立普通文件。
    pub(crate) fn allow_internal_hardlinks(mut self) -> Self {
        self.hardlink_policy = HardlinkPolicy::SplitInternal;
        self
    }
    /// 设置通用闭合硬链接处理策略。
    pub fn hardlink_policy(mut self, policy: HardlinkPolicy) -> Self {
        self.hardlink_policy = policy;
        self
    }
    /// 启用通用文件级小文件复制策略：同卷支持 COW 时，不足有效克隆阈值的小文件或纯小文件目录
    /// 直接高效复制，不再因缺少整簇而阻断或将整批降级为 Standard。
    pub fn allow_small_file_copy(mut self) -> Self {
        self.allow_small_file_copy = true;
        self
    }
    /// 设置启用块克隆的最小文件字节阈值（默认取卷 `cluster_bytes`）。
    pub fn min_clone_bytes(mut self, bytes: u64) -> Self {
        self.min_clone_bytes = Some(bytes);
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
        let junction_bounds = match &self.junction_bounds {
            Some((src_b, dst_b)) => Some((local(src_b)?, local(dst_b)?)),
            None => None,
        };
        Ok(Self {
            src: local(&self.src)?,
            dst: local(&self.dst)?,
            junction_bounds,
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
        let junction_bounds = match &self.junction_bounds {
            Some((src_b, dst_b)) => {
                let src_path = local(src_b)?;
                let dst_path = local(dst_b)?;
                let src_chain = Chain::open(&src_path).map_err(|e| e.at(&src_path))?;
                if !src_chain.last().metadata()?.is_dir() {
                    return Err(unsafe_path("源边界路径不是目录").at(&src_path));
                }
                if !source.ids.contains(src_chain.ids.last().unwrap()) {
                    return Err(unsafe_path("源路径超出允许边界").at(&self.src));
                }
                let src_final = final_path(src_chain.last())?;
                Some(JunctionBounds {
                    src_chain,
                    src_final,
                    src_path,
                    dst_path,
                })
            }
            None => None,
        };
        let mut tree = Tree {
            source,
            target,
            dirs: vec![],
            files: vec![],
            junctions: vec![],
            junction_bounds,
            hardlink_policy: self.hardlink_policy,
            allow_small_file_copy: self.allow_small_file_copy,
            min_clone_bytes: self.min_clone_bytes,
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
            + tree.junctions.capacity() * size_of::<Junction>()
            + tree
                .files
                .iter()
                .chain(&tree.dirs)
                .map(|i| i.path.capacity())
                .sum::<usize>()
            + tree
                .junctions
                .iter()
                .map(|j| j.path.capacity() + j.target_rel.capacity())
                .sum::<usize>();
        if let Err(mut e) = result {
            p.planned.unfinished = p.discovered;
            e.data = Some(Box::new(serde_json::json!(p)));
            return Err(e);
        }
        p.scan_complete = true;
        decide(
            p,
            &mut tree.files,
            tree.allow_small_file_copy,
            tree.min_clone_bytes,
        );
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
            let sparse_ranges = if !meta.dir && meta.is_sparse() && meta.len > 0 {
                query_allocated_ranges(&f, meta.len).map_err(|e| {
                    e.at(if path.as_os_str().is_empty() {
                        &self.src
                    } else {
                        &path
                    })
                    .stage("scan")
                })?
            } else {
                vec![]
            };
            let item = Item {
                path: path.clone(),
                meta,
                parent,
                aligned: 0,
                sparse_ranges,
                hardlink_primary: None,
                expected_target_links: 1,
            };
            if item.meta.dir {
                let idx = tree.dirs.len();
                tree.dirs.push(item);
                tree.plan.directories += 1;
                let mut seen_names = std::collections::HashSet::new();
                for n in names(&f, &self.cancel)? {
                    self.cancel.check()?;
                    let rel = path.join(&n);
                    if !seen_names.insert(n.to_lowercase()) {
                        return Err(unsafe_path("目录中存在大小写冲突项").at(&rel).stage("scan"));
                    }
                    if !include(&rel)? {
                        continue;
                    }
                    let file = child(&f, &n, None, true).map_err(|e| e.at(&rel).stage("scan"))?;
                    if let Some(bounds) = &tree.junction_bounds
                        && is_link(&file).map_err(|e| e.at(&rel).stage("scan"))?
                    {
                        let (target_rel, external_to_src) =
                            resolve_junction_target(&file, bounds, &tree.source, &rel)?;
                        let meta = inspect_junction(&file).map_err(|e| e.at(&rel).stage("scan"))?;
                        tree.junctions.push(Junction {
                            path: rel,
                            meta,
                            parent: idx,
                            target_rel,
                            external_to_src,
                        });
                        continue;
                    }
                    if file.metadata()?.is_dir() {
                        stack.push((rel, Some(idx), file))
                    } else {
                        let allow_hl = self.hardlink_policy != HardlinkPolicy::Reject;
                        let meta = inspect_with_hardlinks(&file, allow_hl)
                            .map_err(|e| e.at(&rel).stage("scan"))?;
                        let sparse_ranges = if meta.is_sparse() && meta.len > 0 {
                            query_allocated_ranges(&file, meta.len)
                                .map_err(|e| e.at(&rel).stage("scan"))?
                        } else {
                            vec![]
                        };
                        tree.files.push(Item {
                            path: rel,
                            meta,
                            parent: Some(idx),
                            aligned: 0,
                            sparse_ranges,
                            hardlink_primary: None,
                            expected_target_links: 1,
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
        if self.hardlink_policy != HardlinkPolicy::Reject {
            validate_hardlink_closure(&mut tree.files, self.hardlink_policy)?;
        }
        self.notify("plan", tree.plan.discovered)
    }
}
fn validate_hardlink_closure(files: &mut [Item], policy: HardlinkPolicy) -> Result<()> {
    use std::collections::HashMap;
    let mut groups: HashMap<Id, Vec<usize>> = HashMap::new();
    for (idx, item) in files.iter().enumerate() {
        if item.meta.nlinks == 0 {
            return Err(Error::new("UNSUPPORTED_FILE", "scan", "文件硬链接数异常").at(&item.path));
        }
        if item.meta.nlinks == 1 {
            continue;
        }
        let entry = groups.entry(item.meta.id.clone()).or_default();
        if let Some(&first_idx) = entry.first()
            && files[first_idx].meta != item.meta
        {
            return Err(changed(&item.path).stage("scan"));
        }
        entry.push(idx);
    }
    for indices in groups.into_values() {
        let first_idx = indices[0];
        let expected = files[first_idx].meta.nlinks as usize;
        let seen = indices.len();
        if seen < expected {
            return Err(Error::new(
                "UNSUPPORTED_FILE",
                "scan",
                format!(
                    "多硬链接文件未在本次目录树内闭环（树内 {seen} 处，实际共 {expected} 个硬链接）"
                ),
            )
            .at(&files[first_idx].path));
        }
        if seen > expected {
            return Err(changed(&files[first_idx].path).stage("scan"));
        }
        if policy == HardlinkPolicy::PreserveInternal {
            let link_cnt = expected as u32;
            files[first_idx].expected_target_links = link_cnt;
            for &member_idx in &indices[1..] {
                files[member_idx].hardlink_primary = Some(first_idx);
                files[member_idx].expected_target_links = link_cnt;
            }
        }
    }
    Ok(())
}
fn relative_within_boundary(target_final: &str, bound_final: &str) -> Option<PathBuf> {
    let t_norm = target_final.trim_end_matches('\\');
    let b_norm = bound_final.trim_end_matches('\\');
    let t_parts: Vec<&str> = t_norm.split('\\').collect();
    let b_parts: Vec<&str> = b_norm.split('\\').collect();
    if t_parts.len() < b_parts.len() {
        return None;
    }
    for (tp, bp) in t_parts.iter().zip(&b_parts) {
        if tp.to_lowercase() != bp.to_lowercase() {
            return None;
        }
    }
    let mut rel = PathBuf::new();
    for part in &t_parts[b_parts.len()..] {
        if !part.is_empty() {
            rel.push(part);
        }
    }
    Some(rel)
}
fn resolve_junction_target(
    f: &File,
    bounds: &JunctionBounds,
    source_chain: &Chain,
    rel: &Path,
) -> Result<(PathBuf, bool)> {
    let Some(raw_target) = read_junction_target(f).map_err(|e| e.at(rel).stage("scan"))? else {
        return Err(unsafe_path("重解析点状态已变化").at(rel).stage("scan"));
    };
    let target_local = local(&raw_target).map_err(|e| e.at(rel).stage("scan"))?;
    let target_chain = Chain::open(&target_local).map_err(|e| {
        if e.code == "SOURCE_NOT_FOUND" {
            unsafe_path("Junction 目标不存在").at(rel).stage("scan")
        } else {
            e.at(rel).stage("scan")
        }
    })?;
    if !target_chain.last().metadata()?.is_dir() {
        return Err(unsafe_path("Junction 目标不是目录").at(rel).stage("scan"));
    }
    if !target_chain
        .ids
        .contains(bounds.src_chain.ids.last().unwrap())
    {
        return Err(unsafe_path("Junction 目标超出允许边界")
            .at(rel)
            .stage("scan"));
    }
    let external_to_src = !target_chain.ids.contains(source_chain.ids.last().unwrap());
    let target_final = final_path(target_chain.last()).map_err(|e| e.at(rel).stage("scan"))?;
    let Some(target_rel) = relative_within_boundary(&target_final, &bounds.src_final) else {
        return Err(unsafe_path("Junction 目标超出允许边界")
            .at(rel)
            .stage("scan"));
    };
    for part in target_rel.iter() {
        let part = part.to_str().ok_or_else(|| {
            unsafe_path("Junction 目标名称编码无效")
                .at(rel)
                .stage("scan")
        })?;
        name(part).map_err(|e| e.at(rel).stage("scan"))?;
    }
    Ok((target_rel, external_to_src))
}
fn changed(p: &Path) -> Error {
    Error::new("SOURCE_CHANGED", "validate", "对象身份或元数据已改变").at(p)
}
fn decide(
    p: &mut Plan,
    files: &mut [Item],
    allow_small_file_copy: bool,
    min_clone_bytes: Option<u64>,
) {
    let c = p.probe.source.cluster_bytes;
    let eff_min_clone = min_clone_bytes.unwrap_or(c).max(c);
    let mode = p.requested_mode;
    let has_data = files
        .iter()
        .any(|i| i.hardlink_primary.is_none() && i.meta.len > 0);
    if !has_data {
        for i in files.iter() {
            if i.hardlink_primary.is_some() {
                p.planned.hardlinked += 1;
            } else {
                p.planned.empty += 1;
            }
        }
        return;
    }
    let has_cloneable = files.iter().any(|i| {
        i.hardlink_primary.is_none() && i.meta.len >= eff_min_clone && i.planned_clone_bytes(c) > 0
    });
    let reason = if let Some(err) = &p.probe.clone_unavailable {
        Some((err.code, err.message.as_str()))
    } else if !has_cloneable && !allow_small_file_copy {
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
        if i.hardlink_primary.is_some() {
            i.aligned = 0;
            p.planned.hardlinked += 1;
            continue;
        }
        let len = i.meta.len;
        let can_clone = !copy && p.probe.clone_unavailable.is_none() && len >= eff_min_clone;
        i.aligned = if can_clone { len - len % c } else { 0 };
        let (planned_cloned, planned_written) = if can_clone {
            (i.planned_clone_bytes(c), i.planned_tail_bytes(i.aligned))
        } else {
            (0, i.planned_copy_bytes())
        };
        if mode == CloneMode::CloneOnly && planned_written > 0 {
            p.blockers.push(
                Error::new(
                    "CLONE_UNSUPPORTED",
                    "plan",
                    format!("需要读写 {} 字节", planned_written),
                )
                .at(&i.path),
            )
        }
        p.planned.add_detailed(len, planned_cloned, planned_written)
    }
    if p.blockers.is_empty() {
        p.actual_mode = Some(if copy {
            CloneMode::Copy
        } else if mode == CloneMode::CloneOnly {
            mode
        } else {
            CloneMode::Clone
        });
        p.backend = if copy || (!has_cloneable && allow_small_file_copy) {
            "copy"
        } else {
            "refs"
        }
    }
}
