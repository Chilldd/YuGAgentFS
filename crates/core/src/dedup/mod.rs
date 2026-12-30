//! 受管工作空间整文件去重。默认只读，写入须由调用方保证全程停写。

mod analyze;
mod crypto;
mod execute;
#[cfg(feature = "experimental-hybrid")]
mod hybrid;
mod index;
mod metrics;
mod resources;
pub use resources::{DedupLimits, IndexMode};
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
    /// 按受管项目键选择，省略时仅允许分析当前工作空间。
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

/// 整文件去重选项。
#[derive(Clone, Debug)]
pub struct DedupOptions {
    #[cfg(feature = "experimental-hybrid")]
    pub hybrid: bool,
    pub scope: DedupScope,
    pub cancel: CancelToken,
    pub limits: DedupLimits,
    pub index: IndexMode,
}

impl DedupOptions {
    pub fn new(scope: DedupScope) -> Self {
        Self {
            #[cfg(feature = "experimental-hybrid")]
            hybrid: false,
            scope,
            cancel: CancelToken::default(),
            limits: DedupLimits::default(),
            index: IndexMode::default(),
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
        self.plan_dedup_inner(opts, false)
    }

    /// 仅限调用方已停止所选工作空间全部写入时使用。总是重新规划，不接受外部计划。
    pub fn execute_dedup_offline(&self, opts: &DedupOptions) -> Result<DedupPlan> {
        self.plan_dedup_inner(opts, true)
    }
}
