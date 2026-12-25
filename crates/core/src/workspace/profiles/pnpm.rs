use crate::{
    Error, Result, operation_id,
    storage::platform::{Chain, child, id, local, name, reject_link, remove, replace},
    unsafe_path,
    workspace::{invalid, is_not_found, relative},
};
use serde::{Deserialize, Serialize};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
};

/// pnpm 依赖树元数据路径修正报告。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PnpmRebaseReport {
    pub modules_yaml_updated: bool,
    pub workspace_state_updated: bool,
    pub rewritten_entries: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SepStyle {
    Backslash,
    Slash,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuoteStyle {
    Unquoted,
    Single,
    Double,
}

fn split_normalized_path(raw: &str) -> Result<(Option<char>, Vec<String>, SepStyle)> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(unsafe_path("pnpm 元数据包含空路径或控制字符").at(raw));
    }
    let sep = if raw.contains('/') && !raw.contains('\\') {
        SepStyle::Slash
    } else {
        SepStyle::Backslash
    };
    let unified = raw.replace('/', "\\");
    let stripped = unified.strip_prefix(r"\\?\").unwrap_or(&unified);
    if stripped.starts_with('\\') {
        return Err(unsafe_path("pnpm 元数据包含不支持的网络或设备路径").at(raw));
    }
    let bytes = stripped.as_bytes();
    let (drive, rest) = if bytes.len() >= 2 && bytes[1] == b':' {
        if !bytes[0].is_ascii_alphabetic() {
            return Err(unsafe_path("pnpm 元数据路径盘符无效").at(raw));
        }
        let after = &stripped[2..];
        if !after.is_empty() && !after.starts_with('\\') {
            return Err(unsafe_path("pnpm 元数据包含非绝对盘符路径").at(raw));
        }
        (Some((bytes[0] as char).to_ascii_lowercase()), after)
    } else {
        (None, stripped)
    };
    let mut parts = vec![];
    for part in rest.split('\\').filter(|s| !s.is_empty()) {
        if part == "." || part == ".." {
            return Err(unsafe_path("pnpm 元数据路径包含非法相对分量").at(raw));
        }
        name(part)?;
        parts.push(part.to_owned());
    }
    Ok((drive, parts, sep))
}

fn path_parts(abs: &Path) -> Result<(char, Vec<String>)> {
    let raw = abs
        .to_str()
        .ok_or_else(|| unsafe_path("路径编码无效").at(abs))?;
    let (drive, parts, _) = split_normalized_path(raw)?;
    let drive = drive.ok_or_else(|| unsafe_path("路径缺少本地盘符").at(abs))?;
    Ok((drive, parts))
}

fn format_path(dst_abs: &Path, tail: &[String], sep: SepStyle) -> Result<String> {
    let mut base = dst_abs
        .to_str()
        .ok_or_else(|| unsafe_path("目标路径编码无效").at(dst_abs))?
        .replace('/', "\\");
    if base.len() > 3 {
        while base.ends_with('\\') {
            base.pop();
        }
    }
    let delim = match sep {
        SepStyle::Backslash => '\\',
        SepStyle::Slash => '/',
    };
    if sep == SepStyle::Slash {
        base = base.replace('\\', "/");
    }
    if tail.is_empty() {
        return Ok(base);
    }
    let mut out = base;
    for part in tail {
        if !out.ends_with(delim) {
            out.push(delim);
        }
        out.push_str(part);
    }
    Ok(out)
}

fn has_prefix(drive: char, parts: &[String], prefix_drive: char, prefix_parts: &[String]) -> bool {
    drive == prefix_drive
        && parts.len() >= prefix_parts.len()
        && parts
            .iter()
            .zip(prefix_parts)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// 将位于 `src_abs` 下的路径重映射到 `dst_abs`；若已位于 `dst_abs` 则保持不变；
/// 若位于两者之外则返回 `Ok(None)`。
fn remap_path_prefix(raw: &str, src_abs: &Path, dst_abs: &Path) -> Result<Option<(String, bool)>> {
    let (src_drive, src_parts) = path_parts(src_abs)?;
    let (dst_drive, dst_parts) = path_parts(dst_abs)?;
    let (drive_opt, parts, sep) = split_normalized_path(raw)?;
    let Some(drive) = drive_opt else {
        return Ok(None);
    };
    if has_prefix(drive, &parts, src_drive, &src_parts) {
        let tail = &parts[src_parts.len()..];
        let remapped = format_path(dst_abs, tail, sep)?;
        return Ok(Some((remapped, true)));
    }
    if has_prefix(drive, &parts, dst_drive, &dst_parts) {
        return Ok(Some((raw.to_owned(), false)));
    }
    Ok(None)
}

fn is_path_boundary_after(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => matches!(
            c,
            '\\' | '/' | '\'' | '"' | ' ' | '\t' | '\r' | '\n' | ',' | '}' | ']' | ':' | ';'
        ),
    }
}

fn is_path_boundary_before(ch: Option<char>) -> bool {
    match ch {
        None => true,
        Some(c) => !c.is_ascii_alphanumeric() && c != '_' && c != '-',
    }
}

fn contains_needle_with_boundary(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let hay_lower = haystack.to_lowercase();
    let needle_lower = needle.to_lowercase();
    let mut start = 0;
    while let Some(pos) = hay_lower[start..].find(&needle_lower) {
        let abs_pos = start + pos;
        let end_pos = abs_pos + needle_lower.len();
        let before = hay_lower[..abs_pos].chars().next_back();
        let after = hay_lower[end_pos..].chars().next();
        if is_path_boundary_before(before) && is_path_boundary_after(after) {
            return true;
        }
        start = abs_pos + needle_lower.len().max(1);
    }
    false
}

/// 校验文本中不再残留源工作树路径（覆盖反斜杠、正斜杠及 JSON/YAML 双反斜杠转义形式）。
fn contains_source_path(content: &str, src_abs: &Path) -> Result<bool> {
    let mut backslash = src_abs
        .to_str()
        .ok_or_else(|| unsafe_path("源路径编码无效").at(src_abs))?
        .replace('/', "\\");
    if backslash.len() > 3 {
        while backslash.ends_with('\\') {
            backslash.pop();
        }
    }
    let slash = backslash.replace('\\', "/");
    let json_escaped =
        serde_json::to_string(&backslash).map_err(|_| unsafe_path("无法编码源路径"))?;
    let escaped = json_escaped
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(&json_escaped);
    Ok(contains_needle_with_boundary(content, &backslash)
        || contains_needle_with_boundary(content, &slash)
        || contains_needle_with_boundary(content, escaped))
}

fn decode_yaml_scalar(raw_val: &str) -> Result<(String, QuoteStyle)> {
    let trimmed = raw_val.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        let inner = &trimmed[1..trimmed.len() - 1];
        Ok((inner.replace("''", "'"), QuoteStyle::Single))
    } else if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let decoded: String = serde_json::from_str(trimmed)
            .map_err(|_| invalid(".modules.yaml 中 virtualStoreDir 双引号字符串无效"))?;
        Ok((decoded, QuoteStyle::Double))
    } else {
        Ok((trimmed.to_owned(), QuoteStyle::Unquoted))
    }
}

fn encode_yaml_scalar(val: &str, style: QuoteStyle) -> Result<String> {
    match style {
        QuoteStyle::Unquoted => Ok(val.to_owned()),
        QuoteStyle::Single => Ok(format!("'{}'", val.replace('\'', "''"))),
        QuoteStyle::Double => {
            serde_json::to_string(val).map_err(|_| invalid("无法编码 virtualStoreDir 字符串"))
        }
    }
}

fn rewrite_modules_yaml(content: &str, src_abs: &Path, dst_abs: &Path) -> Result<(String, usize)> {
    let mut out = String::with_capacity(content.len());
    let mut rewritten = 0usize;

    for segment in content.split_inclusive('\n') {
        let (line, ending) = if let Some(stripped) = segment.strip_suffix("\r\n") {
            (stripped, "\r\n")
        } else if let Some(stripped) = segment.strip_suffix('\n') {
            (stripped, "\n")
        } else {
            (segment, "")
        };

        let trimmed_start = line.trim_start_matches([' ', '\t']);
        let indent_len = line.len() - trimmed_start.len();
        if let Some(rest) = trimmed_start.strip_prefix("virtualStoreDir:") {
            let (decoded, quote_style) = decode_yaml_scalar(rest)?;
            let Some((new_path, changed)) = remap_path_prefix(&decoded, src_abs, dst_abs)? else {
                return Err(
                    unsafe_path(".modules.yaml 的 virtualStoreDir 指向源目录之外的路径")
                        .at(&decoded),
                );
            };
            if changed {
                let encoded = encode_yaml_scalar(&new_path, quote_style)?;
                out.push_str(&line[..indent_len]);
                out.push_str("virtualStoreDir: ");
                out.push_str(&encoded);
                out.push_str(ending);
                rewritten += 1;
                continue;
            }
        }
        out.push_str(line);
        out.push_str(ending);
    }

    if contains_source_path(&out, src_abs)? {
        return Err(Error::new(
            "VALIDATION_FAILED",
            "pnpm",
            "重写 .modules.yaml 后仍残留源目录路径",
        ));
    }
    Ok((out, rewritten))
}

fn rewrite_workspace_state(
    content: &str,
    src_abs: &Path,
    dst_abs: &Path,
) -> Result<(String, usize)> {
    let mut root: serde_json::Value = serde_json::from_str(content)
        .map_err(|_| invalid(".pnpm-workspace-state-v1.json 不是有效的 JSON"))?;
    let obj = root
        .as_object_mut()
        .ok_or_else(|| invalid(".pnpm-workspace-state-v1.json 顶层必须为对象"))?;

    let mut rewritten = 0usize;
    if let Some(projects_val) = obj.get_mut("projects")
        && !projects_val.is_null()
    {
        let projects = projects_val
            .as_object()
            .ok_or_else(|| invalid(".pnpm-workspace-state-v1.json 的 projects 字段必须为对象"))?;
        let mut new_projects = serde_json::Map::with_capacity(projects.len());
        for (key, value) in projects {
            let Some((mapped, changed)) = remap_path_prefix(key, src_abs, dst_abs)? else {
                return Err(unsafe_path(
                    ".pnpm-workspace-state-v1.json 包含源目录之外的项目路径键",
                )
                .at(key));
            };
            if new_projects.contains_key(&mapped) {
                return Err(
                    unsafe_path(".pnpm-workspace-state-v1.json 路径重映射后发生键碰撞").at(&mapped),
                );
            }
            if changed {
                rewritten += 1;
            }
            new_projects.insert(mapped, value.clone());
        }
        *projects_val = serde_json::Value::Object(new_projects);
    }

    let mut serialized = serde_json::to_string_pretty(&root)
        .map_err(|_| invalid("无法序列化 .pnpm-workspace-state-v1.json"))?;
    serialized.push('\n');

    if contains_source_path(&serialized, src_abs)? {
        return Err(Error::new(
            "VALIDATION_FAILED",
            "pnpm",
            "重写 .pnpm-workspace-state-v1.json 后仍残留源目录路径",
        ));
    }
    Ok((serialized, rewritten))
}

fn read_regular_text(
    dir: &std::fs::File,
    filename: &str,
    full_path: &Path,
) -> Result<Option<String>> {
    let mut file = match child(dir, filename, None, true) {
        Ok(f) => f,
        Err(e) if is_not_found(&e) => return Ok(None),
        Err(e) => return Err(e.at(full_path)),
    };
    reject_link(&file).map_err(|e| e.at(full_path))?;
    if file.metadata()?.is_dir() {
        return Err(unsafe_path("pnpm 元数据目标不能是目录").at(full_path));
    }
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|e| Error::from(e).stage("pnpm").at(full_path))?;
    Ok(Some(content))
}

fn write_atomic_replace(
    dir: &std::fs::File,
    filename: &str,
    content: &str,
    full_path: &Path,
) -> Result<()> {
    let tmp_name = format!(".yug-pnpm-{}.tmp", operation_id());
    let mut tmp = child(dir, &tmp_name, Some(false), false).map_err(|e| e.at(full_path))?;
    let res = (|| -> Result<()> {
        tmp.write_all(content.as_bytes())
            .map_err(|e| Error::from(e).stage("pnpm").at(full_path))?;
        tmp.sync_all()
            .map_err(|e| Error::from(e).stage("pnpm").at(full_path))?;
        replace(&tmp, dir, filename).map_err(|e| e.at(full_path))
    })();
    if let Err(mut e) = res {
        if let Err(cleanup) = remove(&tmp) {
            e.message.push_str(&format!("，临时文件清理失败 {cleanup}"));
        }
        return Err(e);
    }
    Ok(())
}

/// 修正已恢复 pnpm `node_modules` 中的绝对路径元数据：
/// - `.modules.yaml` 中的 `virtualStoreDir`
/// - `.pnpm-workspace-state-v1.json` 中的 `projects` 键
///
/// 全程基于已验证目录句柄操作，拒绝重解析点与源目录外越界路径。
#[allow(dead_code)]
pub(crate) fn rebase_metadata(
    src_root: &Path,
    dst_root: &Path,
    rel_node_modules: &str,
) -> Result<PnpmRebaseReport> {
    relative(rel_node_modules)?;
    let src_abs = local(src_root)?;
    let dst_abs = local(dst_root)?;

    let (src_drive, src_parts) = path_parts(&src_abs)?;
    let (dst_drive, dst_parts) = path_parts(&dst_abs)?;
    if src_drive == dst_drive
        && src_parts.len() == dst_parts.len()
        && src_parts
            .iter()
            .zip(&dst_parts)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
    {
        return Err(invalid("pnpm 元数据修正的源目录与目标目录不能相同"));
    }

    let dst_chain = Chain::open(&dst_abs)?;
    let dst_root_id = id(dst_chain.last())?;

    let nm_path: PathBuf = dst_abs.join(rel_node_modules);
    let nm_chain = Chain::open(&nm_path)?;
    if !nm_chain.ids.contains(&dst_root_id) {
        return Err(unsafe_path("pnpm node_modules 目标发生目录逃逸").at(&nm_path));
    }
    if !nm_chain.last().metadata()?.is_dir() {
        return Err(unsafe_path("pnpm node_modules 目标必须是目录").at(&nm_path));
    }

    let mut report = PnpmRebaseReport::default();

    let modules_name = ".modules.yaml";
    let modules_path = nm_path.join(modules_name);
    if let Some(raw) = read_regular_text(nm_chain.last(), modules_name, &modules_path)? {
        let (updated, count) = rewrite_modules_yaml(&raw, &src_abs, &dst_abs)?;
        if count > 0 {
            write_atomic_replace(nm_chain.last(), modules_name, &updated, &modules_path)?;
            report.modules_yaml_updated = true;
            report.rewritten_entries += count;
        }
    }

    let state_name = ".pnpm-workspace-state-v1.json";
    let state_path = nm_path.join(state_name);
    if let Some(raw) = read_regular_text(nm_chain.last(), state_name, &state_path)? {
        let (updated, count) = rewrite_workspace_state(&raw, &src_abs, &dst_abs)?;
        if count > 0 {
            write_atomic_replace(nm_chain.last(), state_name, &updated, &state_path)?;
            report.workspace_state_updated = true;
            report.rewritten_entries += count;
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebase_modules_yaml_backslash_and_slash_and_quoted() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        // 故意使用共享前缀名 "seed-copy"，验证边界检查不会误报残留
        let dst = tmp.path().join("seed-copy");
        let nm = dst.join("node_modules");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&nm).unwrap();

        let src_str = local(&src).unwrap().to_string_lossy().to_string();
        let dst_str = local(&dst).unwrap().to_string_lossy().to_string();

        // 1. 无引号反斜杠（与 pnpm_compare.py 一致）
        let yaml_backslash = format!(
            "hoistPattern:\n  - '*'\nvirtualStoreDir: {src_str}\\node_modules\\.pnpm\nstoreDir: C:\\store\\v10\n"
        );
        std::fs::write(nm.join(".modules.yaml"), &yaml_backslash).unwrap();
        let rep = rebase_metadata(&src, &dst, "node_modules").unwrap();
        assert!(rep.modules_yaml_updated);
        assert!(!rep.workspace_state_updated);
        assert_eq!(rep.rewritten_entries, 1);
        let updated = std::fs::read_to_string(nm.join(".modules.yaml")).unwrap();
        assert!(updated.contains(&format!("virtualStoreDir: {dst_str}\\node_modules\\.pnpm")));
        assert!(!contains_source_path(&updated, &local(&src).unwrap()).unwrap());

        // 2. 正斜杠 + 大小写差异
        let src_slash_upper = src_str.replace('\\', "/").to_uppercase();
        let dst_slash = dst_str.replace('\\', "/");
        let yaml_slash = format!(
            "virtualStoreDir: '{src_slash_upper}/node_modules/.pnpm'\r\nlayoutVersion: 5\r\n"
        );
        std::fs::write(nm.join(".modules.yaml"), &yaml_slash).unwrap();
        let rep2 = rebase_metadata(&src, &dst, "node_modules").unwrap();
        assert!(rep2.modules_yaml_updated);
        let updated2 = std::fs::read_to_string(nm.join(".modules.yaml")).unwrap();
        assert!(updated2.contains(&format!(
            "virtualStoreDir: '{dst_slash}/node_modules/.pnpm'\r\n"
        )));

        // 3. 双引号 JSON 转义反斜杠
        let src_escaped =
            serde_json::to_string(&format!("{src_str}\\node_modules\\.pnpm")).unwrap();
        let dst_escaped =
            serde_json::to_string(&format!("{dst_str}\\node_modules\\.pnpm")).unwrap();
        let yaml_double = format!("virtualStoreDir: {src_escaped}\n");
        std::fs::write(nm.join(".modules.yaml"), &yaml_double).unwrap();
        let rep3 = rebase_metadata(&src, &dst, "node_modules").unwrap();
        assert!(rep3.modules_yaml_updated);
        let updated3 = std::fs::read_to_string(nm.join(".modules.yaml")).unwrap();
        assert!(updated3.contains(&format!("virtualStoreDir: {dst_escaped}")));
    }

    #[test]
    fn rebase_modules_yaml_rejects_residual_source_path() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        let dst = tmp.path().join("dest");
        let nm = dst.join("node_modules");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&nm).unwrap();

        let src_str = local(&src).unwrap().to_string_lossy().to_string();
        let yaml = format!(
            "virtualStoreDir: {src_str}\\node_modules\\.pnpm\nextraRef: {src_str}\\other\n"
        );
        std::fs::write(nm.join(".modules.yaml"), &yaml).unwrap();
        let err = rebase_metadata(&src, &dst, "node_modules").unwrap_err();
        assert_eq!(err.code, "VALIDATION_FAILED");
    }

    #[test]
    fn rebase_workspace_state_multi_projects_and_reject_outside_key() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        let dst = tmp.path().join("ws_target");
        let nm = dst.join("node_modules");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&nm).unwrap();

        let src_str = local(&src).unwrap().to_string_lossy().to_string();
        let dst_str = local(&dst).unwrap().to_string_lossy().to_string();

        let state_json = serde_json::json!({
            "settings": { "autoInstallPeers": true },
            "projects": {
                src_str.clone(): { "name": "root" },
                format!("{src_str}\\apps\\site"): { "name": "site" },
                format!("{src_str}\\libs\\ui"): { "name": "local-ui" }
            }
        });
        std::fs::write(
            nm.join(".pnpm-workspace-state-v1.json"),
            serde_json::to_string_pretty(&state_json).unwrap(),
        )
        .unwrap();

        let rep = rebase_metadata(&src, &dst, "node_modules").unwrap();
        assert!(!rep.modules_yaml_updated);
        assert!(rep.workspace_state_updated);
        assert_eq!(rep.rewritten_entries, 3);

        let raw_after = std::fs::read_to_string(nm.join(".pnpm-workspace-state-v1.json")).unwrap();
        assert!(!contains_source_path(&raw_after, &local(&src).unwrap()).unwrap());
        let parsed: serde_json::Value = serde_json::from_str(&raw_after).unwrap();
        let projects = parsed["projects"].as_object().unwrap();
        assert!(projects.contains_key(&dst_str));
        assert!(projects.contains_key(&format!("{dst_str}\\apps\\site")));
        assert!(projects.contains_key(&format!("{dst_str}\\libs\\ui")));

        // 含源目录之外的非法路径键必须被拒绝，且文件不被篡改
        let outside_json = serde_json::json!({
            "projects": {
                format!("{src_str}\\apps\\site"): { "name": "site" },
                "C:\\outside\\evil": { "name": "evil" }
            }
        });
        let outside_text = serde_json::to_string_pretty(&outside_json).unwrap();
        std::fs::write(nm.join(".pnpm-workspace-state-v1.json"), &outside_text).unwrap();
        let err = rebase_metadata(&src, &dst, "node_modules").unwrap_err();
        assert_eq!(err.code, "PATH_UNSAFE");
        assert_eq!(
            std::fs::read_to_string(nm.join(".pnpm-workspace-state-v1.json")).unwrap(),
            outside_text
        );
    }

    #[test]
    fn rebase_rejects_reparse_point_and_directory_target() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("seed");
        let dst = tmp.path().join("dest");
        let nm = dst.join("node_modules");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&nm).unwrap();

        // 目标 .modules.yaml 如果是目录，拒绝修改
        std::fs::create_dir(nm.join(".modules.yaml")).unwrap();
        let err = rebase_metadata(&src, &dst, "node_modules").unwrap_err();
        assert_eq!(err.code, "PATH_UNSAFE");
        std::fs::remove_dir(nm.join(".modules.yaml")).unwrap();

        // 目标 .modules.yaml 如果是目录 junction（重解析点，Windows 无需管理员权限即可创建），拒绝修改
        let decoy = tmp.path().join("decoy");
        std::fs::create_dir(&decoy).unwrap();
        let out = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &nm.join(".modules.yaml").to_string_lossy(),
                &decoy.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let err_link = rebase_metadata(&src, &dst, "node_modules").unwrap_err();
        assert_eq!(err_link.code, "PATH_UNSAFE");
    }
}
