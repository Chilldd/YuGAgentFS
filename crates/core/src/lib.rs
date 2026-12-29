//! Windows 本地存储。调用方应保证源稳定，且只在可信目录使用。
pub mod dedup;
#[cfg(any(test, feature = "fault-injection"))]
pub mod fault;
pub mod stats;
pub mod storage;
pub mod volume;
pub mod workspace;
use serde::Serialize;
use std::{io, path::Path};
pub use storage::*;

/// 内部便捷故障注入点：仅在测试或显式启用 `fault-injection` feature 时激活，
/// 普通 Release 构建下编译为零成本空操作，无法通过环境变量或任意运行路径触发。
#[cfg(any(test, feature = "fault-injection"))]
#[allow(dead_code)]
#[inline]
pub(crate) fn maybe_fail(point: impl Into<fault::FaultPoint>, path: Option<&Path>) -> Result<()> {
    fault::maybe_fail(point, path)
}

#[cfg(not(any(test, feature = "fault-injection")))]
#[allow(dead_code)]
#[inline(always)]
pub(crate) fn maybe_fail(_point: &str, _path: Option<&Path>) -> Result<()> {
    Ok(())
}

pub fn operation_id() -> String {
    format!(
        "{:x}-{:x}-{:x}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Error {
    pub code: &'static str,
    pub stage: &'static str,
    pub message: String,
    pub path: Option<String>,
    pub os_code: Option<i32>,
    #[serde(skip)]
    pub data: Option<Box<serde_json::Value>>,
}
pub type Result<T> = std::result::Result<T, Error>;
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{} [{}] {} {}",
            self.stage,
            self.code,
            self.message,
            self.path.as_deref().unwrap_or("")
        )
    }
}
impl std::error::Error for Error {}
impl Error {
    pub fn new(code: &'static str, stage: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            stage,
            message: message.into(),
            path: None,
            os_code: None,
            data: None,
        }
    }
    pub(crate) fn at(mut self, p: impl AsRef<Path>) -> Self {
        self.path = Some(p.as_ref().display().to_string());
        self
    }
    pub(crate) fn stage(mut self, s: &'static str) -> Self {
        self.stage = s;
        self
    }
    pub fn exit_code(&self) -> u8 {
        match self.code {
            "INVALID_ARGUMENT" => 2,
            "TARGET_EXISTS" => 3,
            "VOLUME_MISMATCH" | "CLONE_UNSUPPORTED" | "UNSUPPORTED_FILE" => 4,
            "PATH_UNSAFE" => 5,
            "CANCELLED" => 130,
            _ => 1,
        }
    }
}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        let n = e.raw_os_error();
        let code = match n {
            Some(2 | 3) => "SOURCE_NOT_FOUND",
            Some(5 | 1314) => "ACCESS_DENIED",
            Some(32 | 33) => "FILE_IN_USE",
            Some(80 | 183) => "TARGET_EXISTS",
            Some(112 | 39) => "DISK_FULL",
            _ => "IO_ERROR",
        };
        Self {
            os_code: n,
            ..Self::new(code, "probe", e.to_string())
        }
    }
}
impl From<windows::core::Error> for Error {
    fn from(e: windows::core::Error) -> Self {
        let n = e.code().0;
        if n as u32 >> 16 == 0x8007 {
            io::Error::from_raw_os_error(n & 65535).into()
        } else {
            Self {
                os_code: Some(n),
                ..Self::new("WINDOWS_ERROR", "probe", e.to_string())
            }
        }
    }
}
pub(crate) fn unsafe_path(msg: &str) -> Error {
    Error::new("PATH_UNSAFE", "probe", msg)
}
pub(crate) const MOUNT_NAME: &str = "yugfs.volume";
pub(crate) use volume::verified_root;
