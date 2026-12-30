use crate::{Error, Result};
use std::{path::Path, time::Duration};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IndexMode {
    #[default]
    Auto,
    Disabled,
    Rebuild,
}

#[derive(Debug, Clone)]
pub struct DedupLimits {
    pub timeout: Option<Duration>,
    pub read_bytes: u64,
    /// 扫描记录、映射和工作缓冲的估算预算，不含进程本身。
    pub memory_bytes: u64,
    pub threads: usize,
}

impl Default for DedupLimits {
    fn default() -> Self {
        Self {
            timeout: None,
            read_bytes: u64::MAX,
            memory_bytes: 512 << 20,
            threads: 1,
        }
    }
}

pub(super) struct Budget {
    read: u64,
    memory: u64,
}

impl Budget {
    #[cfg(feature = "experimental-hybrid")]
    pub fn remaining_memory(&self) -> u64 {
        self.memory
    }
    #[cfg(feature = "experimental-hybrid")]
    pub fn release_memory(&mut self, bytes: u64) {
        self.memory += bytes;
    }
    pub fn new(limits: &DedupLimits) -> Result<Self> {
        if !(1..=32).contains(&limits.threads) {
            return Err(Error::new(
                "INVALID_ARGUMENT",
                "arguments",
                "去重线程数须为 1 到 32",
            ));
        }
        let mut budget = Self {
            read: limits.read_bytes,
            memory: limits.memory_bytes,
        };
        // 目录枚举、双向比较及各哈希线程的缓冲。
        budget.memory((2 << 20) + ((limits.threads as u64) << 18), Path::new("."))?;
        Ok(budget)
    }
    pub fn memory(&mut self, bytes: u64, path: &Path) -> Result<()> {
        self.memory = self.memory.checked_sub(bytes).ok_or_else(|| {
            Error::new(
                "MEMORY_BUDGET_EXCEEDED",
                "scan",
                "去重内存预算不足，停止扫描",
            )
            .at(path)
        })?;
        Ok(())
    }
    pub fn read(&mut self, bytes: u64, path: &Path) -> Result<()> {
        self.read = self.read.checked_sub(bytes).ok_or_else(|| {
            Error::new(
                "READ_BUDGET_EXCEEDED",
                "dedup",
                "读取预算不足，当前文件和后续任务未处理",
            )
            .at(path)
        })?;
        Ok(())
    }
}
