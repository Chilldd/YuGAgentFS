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
/// 跟踪/受保护路径的可复用索引。
///
/// 预先规范化分隔符并小写化所有跟踪路径，同时建立严格祖先目录集合，
/// 将 `conflicts_with_tracked` 对祖先目录冲突的判定从全表线性前缀扫描降为 O(1) 哈希查找。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TrackedPathIndex {
    exact: HashSet<String>,
    ancestors: HashSet<String>,
}

impl TrackedPathIndex {
    pub(super) fn from_paths<I, S>(paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let iter = paths.into_iter();
        let (lower, _) = iter.size_hint();
        let mut index = Self {
            exact: HashSet::with_capacity(lower),
            ancestors: HashSet::new(),
        };
        for p in iter {
            index.insert(p.as_ref());
        }
        index
    }

    pub(super) fn insert(&mut self, rel: &str) {
        let norm = normalize_rel_path(rel).to_lowercase();
        if norm.is_empty() || !self.exact.insert(norm.clone()) {
            return;
        }
        // 从深到浅插入严格祖先目录：一旦某个祖先已存在，其更短祖先必然已存在，可直接提前结束。
        for (idx, _) in norm.rmatch_indices('/') {
            let anc = &norm[..idx];
            if self.ancestors.contains(anc) {
                break;
            }
            self.ancestors.insert(anc.to_owned());
        }
    }

    /// 检查相对路径是否与跟踪路径或其双向父子路径冲突：
    /// 1) 空路径或精确命中；
    /// 2) `rel` 是某个跟踪路径的祖先目录（`rel ∈ ancestors`）；
    /// 3) `rel` 是某个跟踪路径的子孙路径（`rel` 的某个祖先在 `exact` 中）。
    pub(super) fn conflicts(&self, rel: &str) -> bool {
        let norm = normalize_rel_path(rel).to_lowercase();
        if norm.is_empty() {
            return true;
        }
        if self.exact.contains(&norm) || self.ancestors.contains(&norm) {
            return true;
        }
        for (idx, _) in norm.match_indices('/') {
            if self.exact.contains(&norm[..idx]) {
                return true;
            }
        }
        false
    }

    /// 检查目录路径本身或其任意祖先是否被受保护文件直接占用。
    /// 若受保护路径仅位于该目录之下（属于 `ancestors` 而非 `exact`），目录本身不冲突，可继续深入过滤子项。
    pub(super) fn blocks_dir(&self, rel: &str) -> bool {
        let norm = normalize_rel_path(rel).to_lowercase();
        if norm.is_empty() || self.exact.contains(&norm) {
            return true;
        }
        for (idx, _) in norm.match_indices('/') {
            if self.exact.contains(&norm[..idx]) {
                return true;
            }
        }
        false
    }
}

/// 检查相对路径是否与 Git 跟踪文件、或其祖先/子孙路径冲突。
pub(super) fn conflicts_with_tracked(rel: &str, tracked: &TrackedPathIndex) -> bool {
    tracked.conflicts(rel)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tracked_path_index_preserves_case_separators_and_bidirectional_conflicts() {
        let raw_tracked = [
            r"Src\Core\Main.rs",
            "/Assets/Icons/Logo.png/",
            "docs/Übersicht/readme.md",
            "Cargo.toml",
        ];
        let index = TrackedPathIndex::from_paths(raw_tracked);
        let cases = [
            ("", true),
            ("/", true),
            ("src/core/main.rs", true),
            (r"SRC\CORE\MAIN.RS", true),
            ("src", true),
            ("SRC/CORE", true),
            (r"src\core\main.rs\nested", true),
            ("assets/icons", true),
            ("assets-cache/icons/logo.png", false),
            ("docs/übersicht", true),
            ("DOCS/ÜBERSICHT/README.MD", true),
            ("cargo.toml/extra", true),
            ("cargo.toml.bak", false),
            ("target/debug/app.exe", false),
        ];

        for (candidate, expected) in cases {
            assert_eq!(
                conflicts_with_tracked(candidate, &index),
                expected,
                "index mismatch for {candidate:?}"
            );
        }

        // 目录拦截：跟踪文件所在祖先目录不应被 blocks_dir 阻断，而文件本身及其子路径应被阻断
        assert!(!index.blocks_dir("src"));
        assert!(!index.blocks_dir(r"SRC\CORE"));
        assert!(index.blocks_dir("src/core/main.rs"));
        assert!(index.blocks_dir(r"SRC\CORE\MAIN.RS\child"));
        assert!(index.blocks_dir(""));
        assert!(!index.blocks_dir("target/debug"));
    }
}
