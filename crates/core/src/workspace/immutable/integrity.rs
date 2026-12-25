use crate::{
    CancelToken, Error, Result,
    storage::platform::{Id, set_tree_readonly_verified},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;

/// 受管不可变对象（Baseline / Snapshot）读取/派生时的完整性校验模式。
///
/// 安全约束：
/// - 默认使用 `FullSha256`，绝不仅凭文件大小、mtime 或只读位证明完整性；
/// - `FastTrusted` 仅在可信只读边界、清单自校验摘要与安全变更检测均通过时生效，
///   任一条件不满足或检测到异常时必须自动回退 `FullSha256`。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VerifyMode {
    #[default]
    FullSha256,
    FastTrusted,
}

/// 为已冻结不可变目录内的普通文件设置 OS 只读属性（防普通误写，不替代 OS 权限隔离）。
pub(crate) fn protect_tree_readonly(dir: &File, expected: &Id, cancel: &CancelToken) -> Result<()> {
    set_tree_readonly_verified(dir, expected, true, cancel)
}

/// 清除已验证目录树上普通文件与子目录的 OS 只读属性（用于安全删除或派生后解除保护）。
pub(crate) fn clear_tree_readonly(dir: &File, expected: &Id, cancel: &CancelToken) -> Result<()> {
    set_tree_readonly_verified(dir, expected, false, cancel)
}

/// 计算任意可序列化清单结构的确定性 SHA-256 摘要，用于检出清单篡改。
pub(crate) fn compute_manifest_digest<T: Serialize>(value: &T) -> Result<String> {
    let bytes = serde_json::to_vec(value)
        .map_err(|e| Error::new("INTERNAL_ERROR", "verify", format!("清单序列化失败：{e}")))?;
    let mut h = Sha256::new();
    h.update(b"yugfs-manifest-v1\0");
    h.update(&bytes);
    Ok(format!("{:x}", h.finalize()))
}
