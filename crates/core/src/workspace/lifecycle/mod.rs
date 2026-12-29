//! 工作空间生命周期管理：记录持久化、活跃锁、租约、只读巡检、安全删除、崩溃恢复与显式 Git 修剪。

mod inspect;
mod lease;
mod lock;
mod prune_git;
mod record;
mod recovery;
mod remove;
#[cfg(test)]
mod tests;

use super::*;

pub(crate) use inspect::load_raw_records_with_errors;
pub use inspect::{
    HeadPreservation, InfoOptions, ListOptions, UsageState, WorkspaceInfo, WorkspaceList,
    WorkspaceStatus, info, list,
};
pub(crate) use inspect::{dedup_authorize_record, dedup_scope_resolution};
pub use lease::{
    LeaseAcquireOptions, LeaseInfo, LeaseList, LeaseListOptions, LeaseReleaseOptions,
    LeaseReleaseResult, WorkspaceLease, acquire_lease_by_id, inspect_leases, release_lease_by_id,
};
pub use prune_git::{
    PrunableWorktree, PruneGitOptions, PruneGitReport, git_worktree_prune,
    git_worktree_prune_preview,
};
pub(crate) use record::{DedupAuthorization, WorkspaceRecord as DedupWorkspaceRecord};
pub use record::{RecordError, RecordState};
#[cfg(test)]
pub(in crate::workspace) use recovery::recover_in_root;
pub use recovery::{RecoverItem, RecoverOptions, RecoverReport, recover};
pub(crate) use remove::validate_removable_path;
pub use remove::{RemoveOptions, RemoveResult, remove};

pub(super) use lock::{WorkspaceLock, check_activity_locks, is_operation_temp_name};
pub(super) use record::{
    WorkspaceRecord, dir_project_key, normalize_rel_path, now_ms, path_eq, resolve_scope,
    save_record,
};

pub fn acquire_lease(opts: &LeaseAcquireOptions) -> Result<WorkspaceLease> {
    let ws = inspect::resolve_target_info(&opts.repo, &opts.target, opts.all)?;
    if ws.status == WorkspaceStatus::IdentityMismatch {
        return Err(unsafe_path("工作空间路径身份不符，拒绝授予租约").at(&ws.path));
    }
    if matches!(ws.record_state, Some(RecordState::Removing)) {
        return Err(Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            "工作空间正在移除中，不能授予新租约",
        )
        .at(&ws.path));
    }
    acquire_lease_by_id(&ws.workspace_id, &opts.holder, &opts.purpose)
}

/// 面向 CLI / 跨进程调用方的持久化租约登记（可选绑定宿主 PID 存活检测；不传 PID 则需显式释放）。
pub fn acquire_external_lease(opts: &LeaseAcquireOptions) -> Result<LeaseInfo> {
    lease::validate_lease_text("holder", &opts.holder)?;
    lease::validate_lease_text("purpose", &opts.purpose)?;
    let ws = inspect::resolve_target_info(&opts.repo, &opts.target, opts.all)?;
    if ws.status == WorkspaceStatus::IdentityMismatch {
        return Err(unsafe_path("工作空间路径身份不符，拒绝授予租约").at(&ws.path));
    }
    if matches!(ws.record_state, Some(RecordState::Removing)) {
        return Err(Error::new(
            "WORKSPACE_IN_USE",
            "lock",
            "工作空间正在移除中，不能授予新租约",
        )
        .at(&ws.path));
    }
    lease::acquire_external_lease_by_id(&ws.workspace_id, &opts.holder, &opts.purpose, opts.pid)
}

pub fn release_lease(opts: &LeaseReleaseOptions) -> Result<LeaseReleaseResult> {
    let ws = inspect::resolve_target_info(&opts.repo, &opts.target, opts.all)?;
    release_lease_by_id(&ws.workspace_id, &opts.lease_id)
}

pub fn list_leases(opts: &LeaseListOptions) -> Result<LeaseList> {
    let ws = inspect::resolve_target_info(&opts.repo, &opts.target, opts.all)?;
    let leases = inspect_leases(&ws.workspace_id)?;
    Ok(LeaseList {
        workspace_id: ws.workspace_id,
        leases,
    })
}
