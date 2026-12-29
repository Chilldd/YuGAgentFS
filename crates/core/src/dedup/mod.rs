//! 主动内容去重：只读整文件规划（Phase 1A）。
//!
//! 只在已授权的受管工作空间范围内扫描受管工作区普通文件，按卷和实际簇大小分析
//! 逻辑重复、已有共享及范围内物理并集变化。本阶段不执行克隆、不修改候选文件、
//! 不开放写入路径，也不发布索引。

mod analyze;
mod crypto;
pub mod model;
mod plan;
mod scan;
#[cfg(test)]
mod tests;

pub use model::*;
pub use plan::{
    PhysicalSnapshot, analyze_physical_snapshot, choose_master, clone_spans, compare_positional,
    continuity_score, intersect_bytes, merge_ranges, plan_content_group, positional_segments,
    simulated_physical_after_plans, union_bytes,
};

use crate::{Engine, Result, storage::CancelToken};
use std::path::PathBuf;

/// 去重分析的范围选择器。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DedupScope {
    /// 当前已授权项目（受管项目键或 `--all` 授权的全部项目）。
    Project {
        repo: PathBuf,
        project: Option<String>,
    },
    /// 按工作空间标识、记录名称或受管路径限定，可重复。
    Workspaces {
        repo: PathBuf,
        project: Option<String>,
        targets: Vec<String>,
    },
}

/// 只读分析选项。
#[derive(Clone, Debug)]
pub struct DedupOptions {
    pub scope: DedupScope,
    pub cancel: CancelToken,
}

impl DedupOptions {
    pub fn new(scope: DedupScope) -> Self {
        Self {
            scope,
            cancel: CancelToken::default(),
        }
    }
    pub fn cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = cancel;
        self
    }
}

impl Engine {
    /// 只读分析受管范围内的整文件去重机会；不调用克隆接口，不修改候选文件。
    pub fn plan_dedup(&self, opts: &DedupOptions) -> Result<DedupPlan> {
        self.plan_dedup_inner(opts)
    }
}
