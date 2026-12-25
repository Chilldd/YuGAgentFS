//! Windows 统一路径规范化与文件系统对象身份比较。
//!
//! 处理场景：
//! - Windows 8.3 短路径与长路径（已存在路径与不存在路径）
//! - 大小写差异、正反斜杠与重复分隔符、`.` / `..` 折叠
//! - 扩展长度路径（`\\?\C:\...`、`\\?\UNC\server\share\...`）
//! - Volume GUID 路径（`\\?\Volume{...}\...`）
//! - UNC 路径（`\\server\share\...`）
//! - Junction / Symlink / 卷挂载点（严格区分叶节点自身身份与跟随重解析点后的目标身份）
//!
//! 对于删除、覆盖、所有权和安全边界判断，优先基于打开句柄获取的 128 位文件身份
//! `FILE_ID_INFO`（`VolumeSerialNumber + FileId128`）与内核权威 `VOLUME_NAME_GUID` 最终路径，
//! 绝不仅依赖脆弱的字符串比较。

use super::platform::{Id, handle, id, is_link};
use std::{
    fs::File,
    io,
    os::windows::io::FromRawHandle,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_FLAGS_AND_ATTRIBUTES, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, GetFinalPathNameByHandleW, GetLongPathNameW, OPEN_EXISTING,
            VOLUME_NAME_DOS, VOLUME_NAME_GUID,
        },
    },
    core::HSTRING,
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum PathRoot {
    Drive(char),
    VolumeGuid(String),
    Unc(String, String),
    Device(String),
    Relative,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LexicalPath {
    root: PathRoot,
    segments: Vec<String>,
}

impl LexicalPath {
    fn parse(p: &Path) -> Self {
        let raw_owned = p.to_string_lossy().replace('/', "\\");
        let raw = raw_owned.as_str();

        // 1) Volume GUID: \\?\Volume{...}\... or \\?\Volume{...}
        if let Some(rest) = strip_ascii_prefix_ci(raw, r"\\?\volume{")
            && let Some((guid_body, after)) = rest.split_once('}')
        {
            let guid = format!("volume{{{}}}", guid_body.to_ascii_lowercase());
            let segments = normalize_segments(after, true);
            return Self {
                root: PathRoot::VolumeGuid(guid),
                segments,
            };
        }

        // 2) Extended UNC: \\?\UNC\server\share\...
        if let Some(rest) = strip_ascii_prefix_ci(raw, r"\\?\unc\") {
            return parse_unc(rest);
        }

        // 3) Extended drive: \\?\X:\... or \\?\X:
        if let Some(rest) = raw.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                let drive = (bytes[0] as char).to_ascii_lowercase();
                let tail = &rest[2..];
                if tail.is_empty() || tail.starts_with('\\') {
                    return Self {
                        root: PathRoot::Drive(drive),
                        segments: normalize_segments(tail, true),
                    };
                }
            }
            return Self {
                root: PathRoot::Device(r"\\?\".to_owned()),
                segments: normalize_segments(rest, true),
            };
        }

        // 4) Device namespace: \\.\...
        if let Some(rest) = raw.strip_prefix(r"\\.\") {
            return Self {
                root: PathRoot::Device(r"\\.\".to_owned()),
                segments: normalize_segments(rest, true),
            };
        }

        // 5) Standard UNC: \\server\share\...
        if let Some(rest) = raw.strip_prefix(r"\\") {
            return parse_unc(rest);
        }

        // 6) Drive absolute path: X:\...
        let bytes = raw.as_bytes();
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'\\'
        {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            return Self {
                root: PathRoot::Drive(drive),
                segments: normalize_segments(&raw[3..], true),
            };
        }

        // 7) 相对路径或盘符相对路径（如 X:foo 或 \foo）：优先通过 std::path::absolute 转为绝对路径再解析
        if let Ok(abs) = std::path::absolute(p) {
            let abs_str = abs.to_string_lossy().replace('/', "\\");
            if abs_str != raw {
                return Self::parse(Path::new(&abs_str));
            }
        }

        Self {
            root: PathRoot::Relative,
            segments: normalize_segments(raw, false),
        }
    }

    fn format_win32(&self, prefix_len: usize) -> String {
        let segs = &self.segments[..prefix_len.min(self.segments.len())];
        match &self.root {
            PathRoot::Drive(d) => {
                let mut out = format!("{}:\\", d.to_ascii_uppercase());
                for (idx, seg) in segs.iter().enumerate() {
                    if idx > 0 {
                        out.push('\\');
                    }
                    out.push_str(seg);
                }
                out
            }
            PathRoot::VolumeGuid(g) => {
                let mut out = format!(r"\\?\{}\", g);
                for (idx, seg) in segs.iter().enumerate() {
                    if idx > 0 {
                        out.push('\\');
                    }
                    out.push_str(seg);
                }
                out
            }
            PathRoot::Unc(server, share) => {
                let mut out = format!(r"\\{}\{}", server, share);
                for seg in segs {
                    out.push('\\');
                    out.push_str(seg);
                }
                out
            }
            PathRoot::Device(prefix) => {
                let mut out = prefix.clone();
                for (idx, seg) in segs.iter().enumerate() {
                    if idx > 0 {
                        out.push('\\');
                    }
                    out.push_str(seg);
                }
                out
            }
            PathRoot::Relative => segs.join("\\"),
        }
    }

    fn format_key(&self) -> String {
        match &self.root {
            PathRoot::Drive(d) => {
                let mut out = format!("{d}:\\");
                for (idx, seg) in self.segments.iter().enumerate() {
                    if idx > 0 {
                        out.push('\\');
                    }
                    out.push_str(&seg.to_lowercase());
                }
                out
            }
            PathRoot::VolumeGuid(g) => {
                let mut out = format!(r"\\?\{}\", g.to_ascii_lowercase());
                for (idx, seg) in self.segments.iter().enumerate() {
                    if idx > 0 {
                        out.push('\\');
                    }
                    out.push_str(&seg.to_lowercase());
                }
                out
            }
            PathRoot::Unc(server, share) => {
                let mut out = format!(
                    r"\\?\unc\{}\{}",
                    server.to_lowercase(),
                    share.to_lowercase()
                );
                for seg in &self.segments {
                    out.push('\\');
                    out.push_str(&seg.to_lowercase());
                }
                out
            }
            PathRoot::Device(prefix) => {
                let mut out = prefix.to_ascii_lowercase();
                for (idx, seg) in self.segments.iter().enumerate() {
                    if idx > 0 {
                        out.push('\\');
                    }
                    out.push_str(&seg.to_lowercase());
                }
                out
            }
            PathRoot::Relative => self
                .segments
                .iter()
                .map(|s| s.to_lowercase())
                .collect::<Vec<_>>()
                .join("\\"),
        }
    }
}

fn parse_unc(rest: &str) -> LexicalPath {
    let mut parts = rest.split('\\').filter(|s| !s.is_empty());
    let server = parts.next().unwrap_or_default().to_owned();
    let share = parts.next().unwrap_or_default().to_owned();
    let tail: String = parts.collect::<Vec<_>>().join("\\");
    LexicalPath {
        root: PathRoot::Unc(server, share),
        segments: normalize_segments(&tail, true),
    }
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix_lower: &str) -> Option<&'a str> {
    if s.len() < prefix_lower.len() || !s.is_char_boundary(prefix_lower.len()) {
        return None;
    }
    if s[..prefix_lower.len()].eq_ignore_ascii_case(prefix_lower) {
        Some(&s[prefix_lower.len()..])
    } else {
        None
    }
}

fn normalize_segments(rest: &str, clamp_at_root: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in rest.split('\\') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            if out.last().is_some_and(|p| p != "..") {
                out.pop();
            } else if !clamp_at_root {
                out.push("..".to_owned());
            }
            continue;
        }
        out.push(part.to_owned());
    }
    out
}

fn to_win32_open_path(path: &str) -> String {
    if path.starts_with(r"\\?\") || path.starts_with(r"\\.\") {
        return path.to_owned();
    }
    if path.len() >= 248 {
        if let Some(unc_rest) = path.strip_prefix(r"\\") {
            return format!(r"\\?\UNC\{unc_rest}");
        }
        let b = path.as_bytes();
        if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
            return format!(r"\\?\{path}");
        }
    }
    path.to_owned()
}

fn open_path_handle(win32_path: &str, follow_reparse: bool) -> io::Result<File> {
    let open_str = to_win32_open_path(win32_path);
    let hstr = HSTRING::from(open_str.as_str());
    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
    if !follow_reparse {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
    let raw = unsafe {
        CreateFileW(
            &hstr,
            FILE_READ_ATTRIBUTES.0,
            share,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(flags.0),
            None,
        )
    };
    match raw {
        Ok(h) if h != INVALID_HANDLE_VALUE && !h.is_invalid() => {
            Ok(unsafe { File::from_raw_handle(h.0) })
        }
        Ok(h) => {
            if !h.is_invalid() && h != INVALID_HANDLE_VALUE {
                unsafe {
                    let _ = CloseHandle(h);
                }
            }
            Err(io::Error::last_os_error())
        }
        Err(e) => Err(io::Error::from_raw_os_error(e.code().0)),
    }
}

fn get_long_path(win32_path: &str) -> Option<String> {
    let open_str = to_win32_open_path(win32_path);
    let src = HSTRING::from(open_str.as_str());
    let mut buf = vec![0u16; 1024];
    loop {
        let len = unsafe { GetLongPathNameW(&src, Some(&mut buf)) } as usize;
        if len == 0 {
            return None;
        }
        if len < buf.len() {
            return String::from_utf16(&buf[..len]).ok();
        }
        if len > 65536 {
            return None;
        }
        buf.resize(len + 1, 0);
    }
}

fn final_path_key(f: &File) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    for flag in [VOLUME_NAME_GUID, VOLUME_NAME_DOS] {
        loop {
            let len = unsafe { GetFinalPathNameByHandleW(handle(f), &mut buf, flag) } as usize;
            if len == 0 {
                break;
            }
            if len < buf.len() {
                if let Ok(raw) = String::from_utf16(&buf[..len]) {
                    return Some(LexicalPath::parse(Path::new(&raw)).format_key());
                }
                break;
            }
            if len > 65536 {
                break;
            }
            buf.resize(len + 1, 0);
        }
    }
    None
}

fn append_segments_to_key(base_key: &str, tail: &[String]) -> String {
    if tail.is_empty() {
        return base_key.to_owned();
    }
    let mut out = base_key.to_owned();
    for seg in tail {
        if !out.ends_with('\\') {
            out.push('\\');
        }
        out.push_str(&seg.to_lowercase());
    }
    out
}

/// 展开任意路径（即使尾部组件不存在）中已存在祖先前缀的 8.3 短路径，得到稳定的逻辑规范键。
fn expand_lexical_key(lex: &LexicalPath) -> String {
    for prefix_len in (0..=lex.segments.len()).rev() {
        let probe = lex.format_win32(prefix_len);
        if let Some(long_str) = get_long_path(&probe) {
            let expanded = LexicalPath::parse(Path::new(&long_str)).format_key();
            return append_segments_to_key(&expanded, &lex.segments[prefix_len..]);
        }
        if prefix_len == 0 {
            break;
        }
    }
    lex.format_key()
}

/// 解析 Windows 路径的文件系统身份与规范位置键。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathIdentity {
    /// 展开 8.3 短路径但不穿越挂载点/链接的逻辑目录树键（小写）。
    pub lexical_key: String,
    /// 不跟随叶节点重解析点时的规范定位键（已存在普通路径或已存在祖先采用内核 `VOLUME_NAME_GUID`）。
    pub canonical_key: String,
    /// 若叶节点存在，不跟随叶节点重解析点打开句柄取得的文件系统身份 `(VolumeSerialNumber, FileId128)`。
    pub leaf_id: Option<Id>,
    /// 叶节点本身是否存在（即使不支持 `FileIdInfo`）。
    pub exists: bool,
    /// 叶节点本身是否是重解析点（Junction / Symlink / MountPoint）。
    pub is_reparse_point: bool,
    /// 跟随叶节点重解析点后的目标文件系统身份（普通对象等同于 `leaf_id`，断链或不存在时为 `None`）。
    pub resolved_id: Option<Id>,
    /// 跟随叶节点重解析点后的规范定位键（普通对象等同于 `canonical_key`；目标不存在时为 `None`）。
    pub resolved_key: Option<String>,
}

pub(crate) fn resolve_path_identity(p: &Path) -> PathIdentity {
    let lex = LexicalPath::parse(p);
    let lexical_key = expand_lexical_key(&lex);
    let full_win32 = lex.format_win32(lex.segments.len());

    // 1) 尝试不跟随叶节点重解析点直接打开目标对象。
    if let Ok(leaf_handle) = open_path_handle(&full_win32, false) {
        let leaf_id = id(&leaf_handle).ok();
        let is_reparse = is_link(&leaf_handle).unwrap_or(false);

        if !is_reparse {
            let canonical_key = final_path_key(&leaf_handle).unwrap_or_else(|| lexical_key.clone());
            return PathIdentity {
                lexical_key,
                canonical_key: canonical_key.clone(),
                leaf_id: leaf_id.clone(),
                exists: true,
                is_reparse_point: false,
                resolved_id: leaf_id,
                resolved_key: Some(canonical_key),
            };
        }

        // 叶节点本身是重解析点（Junction / Symlink / 卷挂载点）：
        // - canonical_key 用“跟随父目录解析后的规范键 + 叶长名”，从而区别于指向的目标，但统一 8.3/大小写/父挂载点；
        // - resolved_id / resolved_key 通过跟随重解析点打开目标获得。
        let leaf_long_name = get_long_path(&full_win32)
            .and_then(|s| LexicalPath::parse(Path::new(&s)).segments.last().cloned())
            .or_else(|| lex.segments.last().cloned());

        let canonical_key = if lex.segments.is_empty() {
            final_path_key(&leaf_handle).unwrap_or_else(|| lexical_key.clone())
        } else {
            let parent_win32 = lex.format_win32(lex.segments.len() - 1);
            let parent_key = open_path_handle(&parent_win32, true)
                .ok()
                .and_then(|pf| final_path_key(&pf))
                .unwrap_or_else(|| {
                    LexicalPath {
                        root: lex.root.clone(),
                        segments: lex.segments[..lex.segments.len() - 1].to_vec(),
                    }
                    .format_key()
                });
            match leaf_long_name {
                Some(name) => append_segments_to_key(&parent_key, &[name]),
                None => parent_key,
            }
        };

        let (resolved_id, resolved_key) = match open_path_handle(&full_win32, true) {
            Ok(target_handle) => (id(&target_handle).ok(), final_path_key(&target_handle)),
            Err(_) => (None, None),
        };

        return PathIdentity {
            lexical_key,
            canonical_key,
            leaf_id,
            exists: true,
            is_reparse_point: true,
            resolved_id,
            resolved_key,
        };
    }

    // 2) 叶节点不存在（或不可直接打开）：沿父目录向上锚定最近的已存在祖先。
    let mut canonical_key = lexical_key.clone();
    if !lex.segments.is_empty() {
        for prefix_len in (0..lex.segments.len()).rev() {
            let probe = lex.format_win32(prefix_len);
            if let Ok(anc_handle) = open_path_handle(&probe, true)
                && let Some(anc_key) = final_path_key(&anc_handle)
            {
                canonical_key = append_segments_to_key(&anc_key, &lex.segments[prefix_len..]);
                break;
            }
        }
    }

    PathIdentity {
        lexical_key,
        canonical_key,
        leaf_id: None,
        exists: false,
        is_reparse_point: false,
        resolved_id: None,
        resolved_key: None,
    }
}

/// 按组件边界检查 `path_key` 是否等于 `root_key` 或位于其子树下。
pub(crate) fn key_starts_with(path_key: &str, root_key: &str) -> bool {
    if path_key == root_key {
        return true;
    }
    if root_key.ends_with('\\') {
        path_key.starts_with(root_key)
    } else {
        path_key.starts_with(root_key) && path_key.as_bytes().get(root_key.len()) == Some(&b'\\')
    }
}

/// 判断两个 Windows 路径是否指代同一文件系统路径/对象。
///
/// - 两者均存在时，优先使用不跟随叶重解析点的 `FILE_ID_INFO`（`VolumeSerialNumber + FileId128`）比对，
///   自动统一 8.3 短路径、大小写、斜杠、`\\?\`、Volume GUID 及祖先挂载点，同时严格区分重解析点自身与目标对象；
/// - 两者均不存在（或文件系统不支持 `FileIdInfo`）时，比对锚定最近已存在祖先后的规范键。
pub(crate) fn path_eq(a: &Path, b: &Path) -> bool {
    let ia = resolve_path_identity(a);
    let ib = resolve_path_identity(b);
    match (&ia.leaf_id, &ib.leaf_id) {
        (Some(id_a), Some(id_b)) => id_a == id_b,
        (None, None) => {
            if ia.exists != ib.exists {
                return false;
            }
            if ia.exists && ia.is_reparse_point != ib.is_reparse_point {
                return false;
            }
            ia.canonical_key == ib.canonical_key
        }
        // 一方拿到了叶节点身份而另一方不存在（或无法打开）：不是同一对象
        _ => false,
    }
}

/// 判断两个路径跟随叶节点重解析点后是否指向同一个真实目标对象。
#[cfg(test)]
pub(crate) fn paths_same_target(a: &Path, b: &Path) -> bool {
    let ia = resolve_path_identity(a);
    let ib = resolve_path_identity(b);
    match (&ia.resolved_id, &ib.resolved_id) {
        (Some(id_a), Some(id_b)) => id_a == id_b,
        _ => {
            let ka = ia.resolved_key.as_deref().unwrap_or(&ia.canonical_key);
            let kb = ib.resolved_key.as_deref().unwrap_or(&ib.canonical_key);
            ka == kb
        }
    }
}

/// 判断 `path` 是否等于 `root` 或位于 `root` 目录树下（安全边界：逻辑树或真实目标树任一命中均视为包含）。
pub(crate) fn path_is_within(path: &Path, root: &Path) -> bool {
    let ip = resolve_path_identity(path);
    let ir = resolve_path_identity(root);

    if key_starts_with(&ip.lexical_key, &ir.lexical_key)
        || key_starts_with(&ip.canonical_key, &ir.canonical_key)
    {
        return true;
    }

    if let (Some(rp), Some(rr)) = (ip.resolved_key.as_deref(), ir.resolved_key.as_deref())
        && key_starts_with(rp, rr)
    {
        return true;
    }

    if let Some(rr) = ir.resolved_key.as_deref()
        && key_starts_with(&ip.canonical_key, rr)
    {
        return true;
    }

    if let Some(rp) = ip.resolved_key.as_deref()
        && key_starts_with(rp, &ir.canonical_key)
    {
        return true;
    }

    if let Some(ref rid) = ir.resolved_id
        && (ip.leaf_id.as_ref() == Some(rid) || ip.resolved_id.as_ref() == Some(rid))
    {
        return true;
    }

    false
}

/// 判断两个路径是否存在重叠或嵌套（含 8.3 短路径、Volume GUID、扩展长度路径、Junction/Symlink/挂载点）。
pub(crate) fn paths_overlap(a: &Path, b: &Path) -> bool {
    path_is_within(a, b) || path_is_within(b, a)
}

/// 返回可用于 HashSet / 锁键 / 去重的稳定规范路径键。
pub(crate) fn canonical_path_key(p: &Path) -> String {
    resolve_path_identity(p).canonical_key
}

/// 尝试将路径中的 8.3 短路径展开为长路径（仅用于显示或与外部工具交互前的规范化，不修改路径结构）。
#[allow(dead_code)]
pub(crate) fn expand_long_path(p: &Path) -> PathBuf {
    let lex = LexicalPath::parse(p);
    for prefix_len in (0..=lex.segments.len()).rev() {
        let probe = lex.format_win32(prefix_len);
        if let Some(long_str) = get_long_path(&probe) {
            let mut out = PathBuf::from(long_str);
            for seg in &lex.segments[prefix_len..] {
                out.push(seg);
            }
            return out;
        }
        if prefix_len == 0 {
            break;
        }
    }
    p.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;

    fn short_path_of(p: &Path) -> Option<PathBuf> {
        let src = HSTRING::from(p.as_os_str());
        let mut buf = vec![0u16; 1024];
        let len = unsafe { GetShortPathNameW(&src, Some(&mut buf)) } as usize;
        if len == 0 || len >= buf.len() {
            return None;
        }
        let s = String::from_utf16(&buf[..len]).ok()?;
        Some(PathBuf::from(s))
    }

    fn create_test_junction(link: &Path, target: &Path) {
        let out = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                target.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn lexical_unc_extended_and_guid_paths_normalize_consistently() {
        assert!(path_eq(
            Path::new(r"\\Server01\ShareA\Dir\Sub\..\File.txt"),
            Path::new(r"\\?\UNC\server01\sharea\dir/file.txt")
        ));
        assert!(path_eq(
            Path::new(r"\\?\Volume{11111111-2222-3333-4444-555555555555}\Foo\Bar\"),
            Path::new(r"\\?\volume{11111111-2222-3333-4444-555555555555}/foo/./bar")
        ));
        assert!(!paths_overlap(
            Path::new(r"\\server\share\app"),
            Path::new(r"\\server\share\app2")
        ));
        assert!(paths_overlap(
            Path::new(r"\\server\share\app"),
            Path::new(r"\\?\UNC\SERVER\SHARE\app\sub")
        ));
    }

    #[test]
    fn existing_nonexistent_volume_guid_extended_and_short_paths_match() {
        let tmp = tempfile::tempdir().unwrap();
        let long_dir = tmp.path().join("very-long-directory-name-for-8dot3-check");
        fs::create_dir_all(&long_dir).unwrap();
        let existing_child = long_dir.join("child-dir");
        fs::create_dir_all(&existing_child).unwrap();
        let missing_child = long_dir.join("not-created-yet");

        // 大小写、斜杠与扩展长度路径
        let forward = PathBuf::from(existing_child.to_string_lossy().replace('\\', "/"));
        let extended = PathBuf::from(format!(r"\\?\{}", existing_child.display()));
        let upper = PathBuf::from(existing_child.to_string_lossy().to_uppercase());
        assert!(path_eq(&existing_child, &forward));
        assert!(path_eq(&existing_child, &extended));
        assert!(path_eq(&existing_child, &upper));

        // 真实 Volume GUID 路径与盘符路径等价（已存在与不存在）
        let id_info = resolve_path_identity(&existing_child);
        assert!(id_info.exists);
        assert!(id_info.leaf_id.is_some());
        if id_info.canonical_key.starts_with(r"\\?\volume{") {
            let guid_existing = PathBuf::from(&id_info.canonical_key);
            assert!(path_eq(&existing_child, &guid_existing));

            let guid_missing = PathBuf::from(&id_info.canonical_key)
                .parent()
                .unwrap()
                .join("not-created-yet");
            assert!(path_eq(&missing_child, &guid_missing));
            assert!(paths_overlap(&long_dir, &guid_missing));
        }

        // 若所在卷启用了 8.3 短文件名，验证已存在和不存在子路径都能精确匹配
        if let Some(short_long_dir) = short_path_of(&long_dir) {
            let short_existing = short_long_dir.join("child-dir");
            let short_missing = short_long_dir.join("not-created-yet");
            assert!(path_eq(&existing_child, &short_existing));
            assert!(path_eq(&missing_child, &short_missing));
            assert!(path_is_within(&short_existing, &long_dir));
            assert!(path_is_within(&short_missing, &long_dir));
            assert!(paths_overlap(&short_long_dir, &existing_child));
            assert!(!paths_overlap(&short_existing, &missing_child));
        }

        // 前缀陷阱：child-dir vs child-dir2
        let sibling = long_dir.join("child-dir2");
        assert!(!paths_overlap(&existing_child, &sibling));
        assert!(!path_is_within(&sibling, &existing_child));
    }

    #[test]
    fn junction_distinguishes_leaf_identity_while_detecting_target_overlap() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real-target");
        let real_sub = real.join("nested");
        fs::create_dir_all(&real_sub).unwrap();
        let ws = tmp.path().join("workspace");
        fs::create_dir_all(&ws).unwrap();
        let link = ws.join("ext-link");
        create_test_junction(&link, &real);

        // Junction 本身不是目标目录本体（安全边界：禁止将链接误认为目标实体）
        assert!(!path_eq(&link, &real));
        // 但跟随重解析点指向同一个真实目标
        assert!(paths_same_target(&link, &real));
        // 通过 Junction 进入的子路径与真实子路径指向同一实体
        assert!(path_eq(&link.join("nested"), &real_sub));
        // 安全重叠检测同时识别逻辑包含与真实目标重叠
        assert!(path_is_within(&link, &ws));
        assert!(paths_overlap(&link, &real));
        assert!(path_is_within(&link.join("nested"), &real));
        // 工作空间根目录与外部目标目录本身不重叠
        assert!(!paths_overlap(&ws, &real));

        let _ = fs::remove_dir(&link);
    }
}
