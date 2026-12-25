use super::{
    SnapshotCaptureScope, SnapshotFileSemantics, SnapshotIntegrityReport, SnapshotManifest,
};
use crate::{
    CancelToken, Error, Result,
    storage::platform::{Id, final_path, hash_tree_contents_with_hardlinks, id},
    workspace::{
        immutable::integrity::{VerifyMode, compute_manifest_digest},
        same,
    },
};
use serde::Serialize;
use std::{path::PathBuf, time::Instant};

/// 用于计算 `SnapshotIntegrity.manifest_digest` 的不可变核心字段投影。
/// 刻意排除易变生命周期字段（`state`、`updated_at_ms`、`last_error`），
/// 使得发布后任何对清单核心元数据或 `tree_digest` 的外部篡改都会被检出。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ImmutableManifestProjection<'a> {
    format_version: u32,
    snapshot_id: &'a str,
    name: &'a str,
    project: &'a str,
    path: &'a PathBuf,
    id: &'a Id,
    source_workspace: &'a PathBuf,
    source_workspace_id: &'a Option<String>,
    is_git_repo: bool,
    main_repo: &'a Option<PathBuf>,
    source_commit: &'a Option<String>,
    git_keep_ref: &'a Option<String>,
    created_at_ms: u64,
    capture_scope: &'a SnapshotCaptureScope,
    file_semantics: &'a SnapshotFileSemantics,
    file_count: u64,
    dir_count: u64,
    logical_bytes: u64,
    algorithm: &'a str,
    tree_digest: &'a str,
    immutability_mode: &'a str,
}

pub(super) fn compute_snapshot_manifest_digest(manifest: &SnapshotManifest) -> Result<String> {
    let proj = ImmutableManifestProjection {
        format_version: manifest.format_version,
        snapshot_id: &manifest.snapshot_id,
        name: &manifest.name,
        project: &manifest.project,
        path: &manifest.path,
        id: &manifest.id,
        source_workspace: &manifest.source_workspace,
        source_workspace_id: &manifest.source_workspace_id,
        is_git_repo: manifest.is_git_repo,
        main_repo: &manifest.main_repo,
        source_commit: &manifest.source_commit,
        git_keep_ref: &manifest.git_keep_ref,
        created_at_ms: manifest.created_at_ms,
        capture_scope: &manifest.capture_scope,
        file_semantics: &manifest.file_semantics,
        file_count: manifest.file_count,
        dir_count: manifest.dir_count,
        logical_bytes: manifest.logical_bytes,
        algorithm: &manifest.integrity.algorithm,
        tree_digest: &manifest.integrity.tree_digest,
        immutability_mode: &manifest.integrity.immutability_mode,
    };
    compute_manifest_digest(&proj)
}

/// 在已持有共享读锁的上下文中核验 Snapshot 清单与目录树内容完整性。
///
/// 安全约束：
/// - 绝不仅凭文件大小、mtime 或只读位证明完整性；
/// - `VerifyMode::FastTrusted` 在未建立独立可信变更日志（USN/隔离只读边界）前，
///   自动回退到 `VerifyMode::FullSha256` 并设置 `fallback_to_full = true`。
pub(super) fn verify_snapshot_manifest_integrity(
    manifest: &SnapshotManifest,
    volume: &str,
    verify_mode: VerifyMode,
    cancel: &CancelToken,
) -> Result<SnapshotIntegrityReport> {
    cancel.check()?;
    let started = Instant::now();
    let mut warnings = vec![];

    // 1. 核验清单自校验摘要（防外部篡改清单元数据或替换 tree_digest）。
    let expected_manifest_digest = manifest.integrity.manifest_digest.as_deref();
    let computed_manifest_digest = compute_snapshot_manifest_digest(manifest)?;
    let manifest_digest_ok =
        expected_manifest_digest.is_some_and(|exp| exp == computed_manifest_digest);
    if !manifest_digest_ok {
        return Ok(SnapshotIntegrityReport {
            snapshot_id: manifest.snapshot_id.clone(),
            verify_mode,
            fallback_to_full: false,
            intact: false,
            identity_matched: false,
            manifest_digest_ok: false,
            content_verified: false,
            expected_digest: Some(manifest.integrity.tree_digest.clone()),
            actual_digest: None,
            expected_file_count: Some(manifest.file_count),
            actual_file_count: None,
            verify_ms: started.elapsed().as_millis() as u64,
            warnings,
            reason: Some("Snapshot 清单摘要不匹配，检测到清单已被外部篡改".into()),
        });
    }

    // 2. 安全打开快照根目录并核验目录身份。
    let root_chain = match same(&manifest.path, volume) {
        Ok(c) => c,
        Err(e) => {
            return Ok(SnapshotIntegrityReport {
                snapshot_id: manifest.snapshot_id.clone(),
                verify_mode,
                fallback_to_full: false,
                intact: false,
                identity_matched: false,
                manifest_digest_ok: true,
                content_verified: false,
                expected_digest: Some(manifest.integrity.tree_digest.clone()),
                actual_digest: None,
                expected_file_count: Some(manifest.file_count),
                actual_file_count: None,
                verify_ms: started.elapsed().as_millis() as u64,
                warnings,
                reason: Some(format!("无法安全打开 Snapshot 目录：{}", e.message)),
            });
        }
    };
    let root_is_dir = root_chain
        .last()
        .metadata()
        .map(|m| m.is_dir())
        .unwrap_or(false);
    if !root_is_dir || id(root_chain.last())? != manifest.id {
        return Ok(SnapshotIntegrityReport {
            snapshot_id: manifest.snapshot_id.clone(),
            verify_mode,
            fallback_to_full: false,
            intact: false,
            identity_matched: false,
            manifest_digest_ok: true,
            content_verified: false,
            expected_digest: Some(manifest.integrity.tree_digest.clone()),
            actual_digest: None,
            expected_file_count: Some(manifest.file_count),
            actual_file_count: None,
            verify_ms: started.elapsed().as_millis() as u64,
            warnings,
            reason: Some("Snapshot 根目录身份或类型与登记清单不符".into()),
        });
    }
    let root_final = final_path(root_chain.last())?;

    // 3. 处理 FastTrusted 回退：在未建立独立可信只读隔离/USN 变更记录边界前，
    //    不允许仅凭只读位/mtime/大小跳过全量内容复核。
    let fallback_to_full = if verify_mode == VerifyMode::FastTrusted {
        warnings.push(
            "当前未建立独立可信变更记录（USN/权限隔离）边界，FastTrusted 已自动回退至 FullSha256 全量复核"
                .into(),
        );
        true
    } else {
        false
    };

    // 4. 全量流式 SHA-256 内容完整性校验（支持受管内部闭合硬链接与内部 Junction）。
    let allow_internal_junctions = !manifest.file_semantics.internal_junctions.is_empty();
    let allow_internal_hardlinks = manifest.file_semantics.hardlink_policy != "reject";
    match hash_tree_contents_with_hardlinks(
        root_chain.last(),
        &manifest.id,
        Some(&root_final),
        allow_internal_junctions,
        allow_internal_hardlinks,
        cancel,
    ) {
        Ok(actual) => {
            let digest_ok = actual.digest == manifest.integrity.tree_digest;
            let count_ok = actual.file_count == manifest.file_count;
            let intact = digest_ok && count_ok;
            let reason = if intact {
                None
            } else if !digest_ok {
                Some("Snapshot 目录文件内容 SHA-256 摘要与发布清单不匹配，检测到外部篡改".into())
            } else {
                Some(format!(
                    "Snapshot 文件数量与发布清单不匹配（预期 {}，实际 {}）",
                    manifest.file_count, actual.file_count
                ))
            };
            Ok(SnapshotIntegrityReport {
                snapshot_id: manifest.snapshot_id.clone(),
                verify_mode,
                fallback_to_full,
                intact,
                identity_matched: true,
                manifest_digest_ok: true,
                content_verified: true,
                expected_digest: Some(manifest.integrity.tree_digest.clone()),
                actual_digest: Some(actual.digest),
                expected_file_count: Some(manifest.file_count),
                actual_file_count: Some(actual.file_count),
                verify_ms: started.elapsed().as_millis() as u64,
                warnings,
                reason,
            })
        }
        Err(e) => Ok(SnapshotIntegrityReport {
            snapshot_id: manifest.snapshot_id.clone(),
            verify_mode,
            fallback_to_full,
            intact: false,
            identity_matched: true,
            manifest_digest_ok: true,
            content_verified: true,
            expected_digest: Some(manifest.integrity.tree_digest.clone()),
            actual_digest: None,
            expected_file_count: Some(manifest.file_count),
            actual_file_count: None,
            verify_ms: started.elapsed().as_millis() as u64,
            warnings,
            reason: Some(format!("Snapshot 内容完整性校验失败：{}", e.message)),
        }),
    }
}

/// 强制校验 Snapshot 完整性；若检测到任何外部篡改或清单损坏，返回 `SNAPSHOT_TAMPERED` 错误。
pub(super) fn ensure_snapshot_integrity(
    manifest: &SnapshotManifest,
    volume: &str,
    verify_mode: VerifyMode,
    cancel: &CancelToken,
) -> Result<SnapshotIntegrityReport> {
    let report = verify_snapshot_manifest_integrity(manifest, volume, verify_mode, cancel)?;
    if !report.intact {
        let mut err = Error::new(
            "SNAPSHOT_TAMPERED",
            "verify",
            format!(
                "检测到受管 Snapshot 已被外部篡改，拒绝使用（{}）",
                report.reason.as_deref().unwrap_or("完整性校验失败")
            ),
        )
        .at(&manifest.path);
        err.data = Some(Box::new(serde_json::json!(report)));
        return Err(err);
    }
    Ok(report)
}
