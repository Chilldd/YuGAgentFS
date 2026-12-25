use super::*;

/// 内置敏感文件/目录判定：严禁静默带入工作空间或快照。
pub(crate) fn is_sensitive_path(p: &Path) -> bool {
    for part in p.iter() {
        let n = part.to_string_lossy().to_ascii_lowercase();
        if n == ".git"
            || n.starts_with(".env")
            || n.starts_with(".yugfs-")
            || n.starts_with(".yug-")
            || n == ".yugfs"
            || n == ".yug"
            || matches!(
                n.as_str(),
                ".npmrc"
                    | ".netrc"
                    | ".git-credentials"
                    | "credentials"
                    | "credentials.toml"
                    | "id_rsa"
                    | "id_dsa"
                    | "id_ecdsa"
                    | "id_ed25519"
                    | ".ssh"
                    | ".aws"
            )
            || [".pem", ".key", ".pfx", ".p12", ".p8", ".jks", ".keystore"]
                .iter()
                .any(|ext| n.ends_with(ext))
        {
            return true;
        }
    }
    false
}

pub(in crate::workspace) fn excluded_extra(p: &Path) -> bool {
    is_sensitive_path(p)
        || p.iter().any(|n| {
            let n = n.to_string_lossy().to_ascii_lowercase();
            n == ".cargo-lock" || n.ends_with(".tmp") || n.ends_with(".lck") || n == "index.lock"
        })
}
/// 检查相对路径是否与 Git 跟踪文件、或其祖先/子孙路径冲突。
pub(super) fn conflicts_with_tracked(rel: &str, tracked_lower: &HashSet<String>) -> bool {
    let norm = normalize_rel_path(rel).to_lowercase();
    if norm.is_empty() {
        return true;
    }
    if tracked_lower.contains(&norm) {
        return true;
    }
    // 检查 rel 是否是某个跟踪文件的祖先目录
    let prefix = format!("{norm}/");
    if tracked_lower.iter().any(|t| t.starts_with(&prefix)) {
        return true;
    }
    // 检查 rel 的某个祖先是否是跟踪文件
    for (idx, _) in norm.match_indices('/') {
        if tracked_lower.contains(&norm[..idx]) {
            return true;
        }
    }
    false
}
