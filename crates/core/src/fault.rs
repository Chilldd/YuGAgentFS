//! 统一测试专用故障注入机制（仅在 `#[cfg(any(test, feature = "fault-injection"))]` 编译）。
//!
//! 安全边界：
//! - 默认构建与正式 Release 构建完全不编译本模块，不读取任何环境变量，不保留运行期后门；
//! - 规则存储于线程局部注册表（`thread_local!`），并发测试互不串扰；
//! - 每次注入返回不可跨线程移动的 RAII `FaultGuard`，离开作用域或发生 panic 时自动清理。
use crate::{Error, Result};
use std::{
    borrow::Cow,
    cell::RefCell,
    fmt, io,
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

/// 常见受控注入点命名约定（也可传入任意自定义点名）。
pub mod points {
    pub const VOLUME_CREATE_VHDX: &str = "volume.create_vhdx";
    pub const VOLUME_ATTACH: &str = "volume.attach";
    pub const VOLUME_INITIALIZE: &str = "volume.initialize";
    pub const VOLUME_PARTITION: &str = "volume.partition";
    pub const VOLUME_FORMAT: &str = "volume.format";
    pub const VOLUME_MOUNT: &str = "volume.mount";
    pub const VOLUME_BEFORE_WRITE_RECORD: &str = "volume.before_write_record";
    pub const VOLUME_AFTER_STAGE: &str = "volume.after_stage";
    pub const STORAGE_TRANSFER: &str = "storage.transfer";
    pub const STORAGE_PERSIST: &str = "storage.persist";
    pub const STORAGE_DUPLICATE_RANGE: &str = "storage.duplicate_range";
    pub const WORKSPACE_LOCK: &str = "workspace.lock";
    pub const WORKSPACE_PERSIST: &str = "workspace.persist";
    pub const WORKSPACE_GIT: &str = "workspace.git";
}

/// 统一支持的 9 类结构化故障模型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaultKind {
    /// 原始 Windows Win32 错误码（如 `5` 权限不足、`112` 磁盘满、`2` 不存在、`32` 文件占用）。
    IoError(i32),
    /// 权限不足（`ACCESS_DENIED`, `osCode = 5`）。
    AccessDenied,
    /// 磁盘空间不足（`DISK_FULL`, `osCode = 112`）。
    DiskFull,
    /// 目标文件或目录不存在（`SOURCE_NOT_FOUND`, `osCode = 2`）。
    NotFound,
    /// 文件/目录/卷对象身份或元数据在校验窗口发生变化（`SOURCE_CHANGED`）。
    IdentityChanged,
    /// 锁竞争或文件被其他进程独占（`FILE_IN_USE`, `osCode = 32`）。
    LockContention,
    /// 模拟进程硬崩溃或异常中断（`INJECTED_CRASH`，与卷建卷日志硬崩溃语义一致）。
    SimulatedCrash,
    /// 状态或记录持久化写入失败（`IO_ERROR`, stage = `persist`）。
    PersistenceFailure,
    /// Git 子命令执行失败（`GIT_ERROR`, stage = `git`）。
    GitFailure,
}

impl FaultKind {
    /// 将注入故障转换为核心统一结构化 `Error`。
    pub fn into_error(self, path: Option<&Path>) -> Error {
        let mut err = match self {
            Self::IoError(raw) => Error::from(io::Error::from_raw_os_error(raw)).stage("fault"),
            Self::AccessDenied => Error {
                os_code: Some(5),
                ..Error::new("ACCESS_DENIED", "fault", "注入故障：权限不足")
            },
            Self::DiskFull => Error {
                os_code: Some(112),
                ..Error::new("DISK_FULL", "fault", "注入故障：磁盘空间不足")
            },
            Self::NotFound => Error {
                os_code: Some(2),
                ..Error::new("SOURCE_NOT_FOUND", "fault", "注入故障：目标对象不存在")
            },
            Self::IdentityChanged => Error::new(
                "SOURCE_CHANGED",
                "validate",
                "注入故障：对象身份或元数据已改变",
            ),
            Self::LockContention => Error {
                os_code: Some(32),
                ..Error::new("FILE_IN_USE", "lock", "注入故障：锁或文件正被占用")
            },
            Self::SimulatedCrash => {
                Error::new("INJECTED_CRASH", "fault", "注入故障：模拟进程异常中断")
            }
            Self::PersistenceFailure => {
                Error::new("IO_ERROR", "persist", "注入故障：持久化记录写入失败")
            }
            Self::GitFailure => Error::new("GIT_ERROR", "git", "注入故障：Git 命令执行失败"),
        };
        if let Some(p) = path {
            err = err.at(p);
        }
        err
    }
}

/// 命名故障注入点标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FaultPoint(Cow<'static, str>);

impl FaultPoint {
    pub fn new(name: impl Into<Cow<'static, str>>) -> Self {
        Self(name.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&'static str> for FaultPoint {
    fn from(value: &'static str) -> Self {
        Self(Cow::Borrowed(value))
    }
}

impl From<String> for FaultPoint {
    fn from(value: String) -> Self {
        Self(Cow::Owned(value))
    }
}

impl fmt::Display for FaultPoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 条件故障回调可见的调用上下文。
#[derive(Debug, Clone)]
pub struct FaultContext {
    pub point: String,
    pub path: Option<PathBuf>,
    /// 本规则已观察到的第几次访问（从 1 开始计数）。
    pub visit_index: usize,
    /// 本规则目前已成功触发的故障次数。
    pub hits_so_far: usize,
}

type FaultHook = Box<dyn FnMut(&FaultContext) -> Option<FaultKind> + 'static>;

enum RuleBehavior {
    /// 跳过前 `skip` 次访问，在第 `skip + 1` 次访问时触发 1 次故障。
    After {
        skip: usize,
        kind: FaultKind,
        fired: bool,
    },
    /// 每次访问均触发故障，直到守卫释放。
    Always { kind: FaultKind },
    /// 由条件回调动态决定是否触发故障及故障类型。
    Hook(FaultHook),
}

struct RuleEntry {
    id: u64,
    point: FaultPoint,
    behavior: RefCell<RuleBehavior>,
    visits: Arc<AtomicUsize>,
    hits: Arc<AtomicUsize>,
}

#[derive(Default)]
struct FaultRegistry {
    rules: Vec<Rc<RuleEntry>>,
}

static NEXT_RULE_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static REGISTRY: RefCell<FaultRegistry> = RefCell::new(FaultRegistry::default());
}

/// 作用域 RAII 故障守卫：离开作用域或发生 panic 时自动移除对应故障规则。
///
/// 显式标记为 `!Send`，防止将绑定于当前线程局部注册表的守卫移动到其他线程导致清理失效。
pub struct FaultGuard {
    id: u64,
    point: FaultPoint,
    visits: Arc<AtomicUsize>,
    hits: Arc<AtomicUsize>,
    disarmed: bool,
    _not_send: PhantomData<Rc<()>>,
}

impl FaultGuard {
    /// 对应的注入点名称。
    pub fn point(&self) -> &FaultPoint {
        &self.point
    }

    /// 本规则实际触发故障的次数（便于断言“故障确实被命中”）。
    pub fn hit_count(&self) -> usize {
        self.hits.load(Ordering::Acquire)
    }

    /// 本注入点在此守卫存活期间被访问的总次数。
    pub fn visit_count(&self) -> usize {
        self.visits.load(Ordering::Acquire)
    }

    /// 提前解除该故障规则。
    pub fn disarm(mut self) {
        self.remove_rule();
        self.disarmed = true;
    }

    fn remove_rule(&self) {
        let _ = REGISTRY.try_with(|reg| {
            reg.borrow_mut().rules.retain(|r| r.id != self.id);
        });
    }
}

impl Drop for FaultGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.remove_rule();
        }
    }
}

fn register_rule(point: FaultPoint, behavior: RuleBehavior) -> FaultGuard {
    let id = NEXT_RULE_ID.fetch_add(1, Ordering::Relaxed);
    let visits = Arc::new(AtomicUsize::new(0));
    let hits = Arc::new(AtomicUsize::new(0));
    let entry = Rc::new(RuleEntry {
        id,
        point: point.clone(),
        behavior: RefCell::new(behavior),
        visits: Arc::clone(&visits),
        hits: Arc::clone(&hits),
    });
    REGISTRY.with(|reg| {
        reg.borrow_mut().rules.push(entry);
    });
    FaultGuard {
        id,
        point,
        visits,
        hits,
        disarmed: false,
        _not_send: PhantomData,
    }
}

/// 注册一次性故障：下一次访问 `point` 时触发 `kind`，后续访问恢复正常。
pub fn once(point: impl Into<FaultPoint>, kind: FaultKind) -> FaultGuard {
    after(point, 0, kind)
}

/// 注册延迟故障：放行前 `skip` 次访问，在第 `skip + 1` 次访问 `point` 时触发 1 次 `kind`。
///
/// 例如：`after("storage.transfer", 0, ...)` 等价于 `once`（第 1 次触发）；
/// `after("storage.transfer", 2, ...)` 放行前 2 次，在第 3 次访问时触发。
pub fn after(point: impl Into<FaultPoint>, skip: usize, kind: FaultKind) -> FaultGuard {
    register_rule(
        point.into(),
        RuleBehavior::After {
            skip,
            kind,
            fired: false,
        },
    )
}

/// 注册持续故障：在守卫释放前，每次访问 `point` 均触发 `kind`。
pub fn always(point: impl Into<FaultPoint>, kind: FaultKind) -> FaultGuard {
    register_rule(point.into(), RuleBehavior::Always { kind })
}

/// 注册条件回调故障：每次访问 `point` 时调用 `hook`，返回 `Some(kind)` 则触发故障，返回 `None` 则放行。
pub fn with_hook<F>(point: impl Into<FaultPoint>, hook: F) -> FaultGuard
where
    F: FnMut(&FaultContext) -> Option<FaultKind> + 'static,
{
    register_rule(point.into(), RuleBehavior::Hook(Box::new(hook)))
}

/// 查询当前线程活跃的故障规则数量（用于测试断言 RAII 清理无残留）。
pub fn active_count() -> usize {
    REGISTRY.with(|reg| reg.borrow().rules.len())
}

/// 在受控路径上检查并执行当前线程已注册的故障注入规则。
///
/// 同一点若存在多层嵌套守卫，按后注册优先（LIFO）依次求值；
/// 规则求值前先释放注册表借用，避免回调内发生重入或读取计数时产生借用冲突。
pub fn maybe_fail(point: impl Into<FaultPoint>, path: Option<&Path>) -> Result<()> {
    let point = point.into();
    let matching: Vec<Rc<RuleEntry>> = REGISTRY.with(|reg| {
        reg.borrow()
            .rules
            .iter()
            .rev()
            .filter(|r| r.point == point)
            .cloned()
            .collect()
    });
    if matching.is_empty() {
        return Ok(());
    }
    for entry in matching {
        let visit_index = entry.visits.fetch_add(1, Ordering::AcqRel) + 1;
        let hits_so_far = entry.hits.load(Ordering::Acquire);
        let triggered = {
            let mut behavior = entry.behavior.borrow_mut();
            match &mut *behavior {
                RuleBehavior::After { skip, kind, fired } => {
                    if !*fired && visit_index == *skip + 1 {
                        *fired = true;
                        Some(kind.clone())
                    } else {
                        None
                    }
                }
                RuleBehavior::Always { kind } => Some(kind.clone()),
                RuleBehavior::Hook(hook) => {
                    let ctx = FaultContext {
                        point: point.as_str().to_owned(),
                        path: path.map(Path::to_path_buf),
                        visit_index,
                        hits_so_far,
                    };
                    hook(&ctx)
                }
            }
        };
        if let Some(kind) = triggered {
            entry.hits.fetch_add(1, Ordering::AcqRel);
            return Err(kind.into_error(path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn once_after_always_and_raii_cleanup() {
        assert_eq!(active_count(), 0);
        {
            let g_once = once("unit.once", FaultKind::AccessDenied);
            assert_eq!(active_count(), 1);
            let err = maybe_fail("unit.once", Some(Path::new("C:\\demo"))).unwrap_err();
            assert_eq!(err.code, "ACCESS_DENIED");
            assert_eq!(err.os_code, Some(5));
            assert_eq!(err.path.as_deref(), Some("C:\\demo"));
            assert_eq!(g_once.hit_count(), 1);
            assert_eq!(g_once.visit_count(), 1);
            // 第二次调用自动放行
            maybe_fail("unit.once", None).unwrap();
            assert_eq!(g_once.hit_count(), 1);
            assert_eq!(g_once.visit_count(), 2);
        }
        assert_eq!(active_count(), 0);

        {
            let g_after = after("unit.after", 2, FaultKind::DiskFull);
            maybe_fail("unit.after", None).unwrap();
            maybe_fail("unit.after", None).unwrap();
            assert_eq!(g_after.hit_count(), 0);
            let err = maybe_fail("unit.after", None).unwrap_err();
            assert_eq!(err.code, "DISK_FULL");
            assert_eq!(err.os_code, Some(112));
            assert_eq!(g_after.hit_count(), 1);
            maybe_fail("unit.after", None).unwrap();
            assert_eq!(g_after.visit_count(), 4);
        }
        assert_eq!(active_count(), 0);

        {
            let g_always = always("unit.always", FaultKind::LockContention);
            for _ in 0..3 {
                assert_eq!(
                    maybe_fail("unit.always", None).unwrap_err().code,
                    "FILE_IN_USE"
                );
            }
            assert_eq!(g_always.hit_count(), 3);
            g_always.disarm();
            assert_eq!(active_count(), 0);
            maybe_fail("unit.always", None).unwrap();
        }
    }

    #[test]
    fn thread_local_isolation_prevents_cross_thread_interference() {
        let guard = always("unit.shared_point", FaultKind::SimulatedCrash);
        assert_eq!(
            maybe_fail("unit.shared_point", None).unwrap_err().code,
            "INJECTED_CRASH"
        );
        std::thread::spawn(|| {
            assert_eq!(active_count(), 0);
            maybe_fail("unit.shared_point", None).unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(guard.hit_count(), 1);
        drop(guard);
        assert_eq!(active_count(), 0);
    }

    #[test]
    fn conditional_hook_and_all_nine_fault_kinds() {
        let g = with_hook("unit.hook", |ctx| {
            if ctx
                .path
                .as_ref()
                .is_some_and(|p| p.to_string_lossy().contains("target.vhdx"))
            {
                Some(FaultKind::PersistenceFailure)
            } else {
                None
            }
        });
        maybe_fail("unit.hook", Some(Path::new("other.txt"))).unwrap();
        let err = maybe_fail("unit.hook", Some(Path::new("target.vhdx"))).unwrap_err();
        assert_eq!(err.code, "IO_ERROR");
        assert_eq!(err.stage, "persist");
        assert_eq!(g.hit_count(), 1);
        assert_eq!(g.visit_count(), 2);
        drop(g);

        let all = [
            (FaultKind::IoError(5), "ACCESS_DENIED", Some(5)),
            (FaultKind::IoError(112), "DISK_FULL", Some(112)),
            (FaultKind::IoError(2), "SOURCE_NOT_FOUND", Some(2)),
            (FaultKind::IoError(32), "FILE_IN_USE", Some(32)),
            (FaultKind::AccessDenied, "ACCESS_DENIED", Some(5)),
            (FaultKind::DiskFull, "DISK_FULL", Some(112)),
            (FaultKind::NotFound, "SOURCE_NOT_FOUND", Some(2)),
            (FaultKind::IdentityChanged, "SOURCE_CHANGED", None),
            (FaultKind::LockContention, "FILE_IN_USE", Some(32)),
            (FaultKind::SimulatedCrash, "INJECTED_CRASH", None),
            (FaultKind::PersistenceFailure, "IO_ERROR", None),
            (FaultKind::GitFailure, "GIT_ERROR", None),
        ];
        for (kind, expected_code, expected_os) in all {
            let err = kind.into_error(None);
            assert_eq!(err.code, expected_code);
            assert_eq!(err.os_code, expected_os);
        }
    }
}
