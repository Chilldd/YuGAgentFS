use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

/// 零外部依赖的纯 Rust SHA-256，用于为工作区源码树生成确定性构建指纹。
struct Sha256 {
    h: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            h: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn compress(h: &mut [u32; 8], block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let off = i * 4;
            *slot =
                u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
        for (i, &wi) in w.iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(Self::K[i])
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                Self::compress(&mut self.h, &block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let block: [u8; 64] = data[..64].try_into().unwrap();
            Self::compress(&mut self.h, &block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        if self.buf_len > 56 {
            let pad = [0u8; 64];
            self.update(&pad[..64 - self.buf_len]);
        }
        let pad = [0u8; 56];
        self.update(&pad[..56 - self.buf_len]);
        self.update(&bit_len.to_be_bytes());
        let mut out = String::with_capacity(64);
        for word in self.h {
            out.push_str(&format!("{word:08x}"));
        }
        out
    }
}

fn resolve_git_dir(start: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some((dir.to_path_buf(), dot_git));
        }
        if dot_git.is_file() {
            let content = fs::read_to_string(&dot_git).ok()?;
            let raw = content.trim().strip_prefix("gitdir:")?.trim();
            let path = PathBuf::from(raw);
            let resolved = if path.is_absolute() {
                path
            } else {
                dir.join(path)
            };
            return Some((dir.to_path_buf(), resolved));
        }
        cur = dir.parent();
    }
    None
}

fn read_git_commit(git_dir: &Path) -> Option<String> {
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
        let common_dir = fs::read_to_string(git_dir.join("commondir"))
            .ok()
            .map(|c| {
                let p = PathBuf::from(c.trim());
                if p.is_absolute() { p } else { git_dir.join(p) }
            })
            .unwrap_or_else(|| git_dir.to_path_buf());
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

fn detect_git_dirty(repo_root: &Path, git_dir: &Path) -> Option<bool> {
    let index_path = git_dir.join("index");
    if index_path.is_file() {
        println!("cargo:rerun-if-changed={}", index_path.display());
    }
    let out = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain=v1", "--untracked-files=normal"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(!String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if !dir.is_dir() {
        return;
    }
    println!("cargo:rerun-if-changed={}", dir.display());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_rs_files(&p, out);
        } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(p);
        }
    }
}

/// 计算工作区核心源码与依赖清单的确定性 SHA-256 指纹，保证同一 Git Commit 下任何代码改动都生成不同 Build ID。
fn compute_source_fingerprint(manifest_dir: &Path) -> String {
    let workspace_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .unwrap_or(manifest_dir);
    let mut files = Vec::new();
    for rel in [
        "Cargo.toml",
        "Cargo.lock",
        "crates/core/Cargo.toml",
        "crates/core/build.rs",
        "crates/cli/Cargo.toml",
    ] {
        let p = workspace_root.join(rel);
        if p.is_file() {
            files.push(p);
        }
    }
    collect_rs_files(&workspace_root.join("crates/core/src"), &mut files);
    collect_rs_files(&workspace_root.join("crates/cli/src"), &mut files);

    let mut rel_files: Vec<(String, PathBuf)> = files
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(workspace_root)
                .unwrap_or(&p)
                .to_string_lossy()
                .replace('\\', "/");
            (rel, p)
        })
        .collect();
    rel_files.sort_by(|a, b| a.0.cmp(&b.0));
    rel_files.dedup_by(|a, b| a.0 == b.0);

    let mut hasher = Sha256::new();
    for (rel, full) in rel_files {
        println!("cargo:rerun-if-changed={}", full.display());
        hasher.update(rel.as_bytes());
        hasher.update(&[0]);
        if let Ok(bytes) = fs::read(&full) {
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(&[0]);
            hasher.update(&bytes);
        }
        hasher.update(&[0xff]);
    }
    let hex = hasher.finalize_hex();
    hex[..16].to_owned()
}

fn main() {
    println!("cargo:rerun-if-env-changed=YUGFS_GIT_COMMIT");
    println!("cargo:rerun-if-env-changed=YUGFS_GIT_DIRTY");
    println!("cargo:rerun-if-env-changed=YUGFS_BUILD_ID");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let git_info = resolve_git_dir(&manifest_dir);

    let commit = env::var("YUGFS_GIT_COMMIT")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| git_info.as_ref().and_then(|(_, gd)| read_git_commit(gd)))
        .unwrap_or_default();

    let dirty_env = env::var("YUGFS_GIT_DIRTY")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "true" | "false" | "1" | "0"))
        .map(|s| s == "true" || s == "1");
    let dirty_val = dirty_env.or_else(|| {
        git_info
            .as_ref()
            .and_then(|(root, gd)| detect_git_dirty(root, gd))
    });
    let dirty = match dirty_val {
        Some(true) => "true",
        Some(false) => "false",
        None => "",
    };

    let source_fingerprint = compute_source_fingerprint(&manifest_dir);
    let features = if env::var_os("CARGO_FEATURE_FAULT_INJECTION").is_some() {
        "fault-injection"
    } else {
        "default"
    };
    let profile = env::var("PROFILE").unwrap_or_else(|_| "unknown".to_owned());
    let target = env::var("TARGET").unwrap_or_else(|_| "unknown".to_owned());
    let build_id = env::var("YUGFS_BUILD_ID")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_default();

    println!("cargo:rustc-env=YUGFS_BUILD_GIT_COMMIT={commit}");
    println!("cargo:rustc-env=YUGFS_BUILD_GIT_DIRTY={dirty}");
    println!("cargo:rustc-env=YUGFS_BUILD_SOURCE_FINGERPRINT={source_fingerprint}");
    println!("cargo:rustc-env=YUGFS_BUILD_FEATURES={features}");
    println!("cargo:rustc-env=YUGFS_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=YUGFS_BUILD_TARGET={target}");
    println!("cargo:rustc-env=YUGFS_BUILD_ID={build_id}");
}
