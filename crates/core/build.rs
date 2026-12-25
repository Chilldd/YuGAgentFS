use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn resolve_git_dir(start: &Path) -> Option<PathBuf> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            let content = fs::read_to_string(&dot_git).ok()?;
            let raw = content.trim().strip_prefix("gitdir:")?.trim();
            let path = PathBuf::from(raw);
            return Some(if path.is_absolute() {
                path
            } else {
                dir.join(path)
            });
        }
        cur = dir.parent();
    }
    None
}

fn read_git_commit(manifest_dir: &Path) -> Option<String> {
    let git_dir = resolve_git_dir(manifest_dir)?;
    let head_path = git_dir.join("HEAD");
    println!("cargo:rerun-if-changed={}", head_path.display());
    let head = fs::read_to_string(&head_path).ok()?;
    let trimmed = head.trim();
    if let Some(rel_ref) = trimmed.strip_prefix("ref:") {
        let rel_ref = rel_ref.trim();
        let ref_path = git_dir.join(rel_ref);
        if ref_path.is_file() {
            println!("cargo:rerun-if-changed={}", ref_path.display());
            if let Ok(sha) = fs::read_to_string(&ref_path) {
                let sha = sha.trim();
                if sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(sha.to_owned());
                }
            }
        }
        // 处理 worktree 指向 commondir 或 packed-refs 的情况
        let common_dir = fs::read_to_string(git_dir.join("commondir"))
            .ok()
            .map(|c| {
                let p = PathBuf::from(c.trim());
                if p.is_absolute() { p } else { git_dir.join(p) }
            })
            .unwrap_or_else(|| git_dir.clone());
        let common_ref = common_dir.join(rel_ref);
        if common_ref.is_file() {
            println!("cargo:rerun-if-changed={}", common_ref.display());
            if let Ok(sha) = fs::read_to_string(&common_ref) {
                let sha = sha.trim();
                if sha.len() >= 7 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Some(sha.to_owned());
                }
            }
        }
        let packed = common_dir.join("packed-refs");
        if packed.is_file() {
            println!("cargo:rerun-if-changed={}", packed.display());
            if let Ok(text) = fs::read_to_string(&packed) {
                for line in text.lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') || line.starts_with('^') {
                        continue;
                    }
                    if let Some((sha, name)) = line.split_once(' ')
                        && name == rel_ref
                        && sha.len() >= 7
                        && sha.bytes().all(|b| b.is_ascii_hexdigit())
                    {
                        return Some(sha.to_owned());
                    }
                }
            }
        }
        return None;
    }
    if trimmed.len() >= 7 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(trimmed.to_owned());
    }
    None
}

fn main() {
    println!("cargo:rerun-if-env-changed=YUGFS_GIT_COMMIT");
    println!("cargo:rerun-if-env-changed=YUGFS_GIT_DIRTY");
    println!("cargo:rerun-if-env-changed=YUGFS_BUILD_ID");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let commit = env::var("YUGFS_GIT_COMMIT")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| read_git_commit(&manifest_dir))
        .unwrap_or_default();

    let dirty = env::var("YUGFS_GIT_DIRTY")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "true" | "false" | "1" | "0"))
        .map(|s| {
            if s == "true" || s == "1" {
                "true"
            } else {
                "false"
            }
        })
        .unwrap_or("");

    let profile = env::var("PROFILE").unwrap_or_else(|_| "unknown".to_owned());
    let target = env::var("TARGET").unwrap_or_else(|_| "unknown".to_owned());
    let build_id = env::var("YUGFS_BUILD_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    println!("cargo:rustc-env=YUGFS_BUILD_GIT_COMMIT={commit}");
    println!("cargo:rustc-env=YUGFS_BUILD_GIT_DIRTY={dirty}");
    println!("cargo:rustc-env=YUGFS_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=YUGFS_BUILD_TARGET={target}");
    println!("cargo:rustc-env=YUGFS_BUILD_ID={build_id}");
}
