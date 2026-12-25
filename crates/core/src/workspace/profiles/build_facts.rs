use super::{Project, Task, check_sensitive, join, matches_task, regular, suggest};
use crate::{
    Result,
    workspace::{Repo, digest, invalid},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// 用于构建兼容性判定的只读事实摘要，不记录凭据或环境变量全集。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BuildFacts {
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_version: Option<String>,
    #[serde(default)]
    pub lock_files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_digest: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub outputs: Vec<String>,
}

impl BuildFacts {
    /// 注入经外部可信构建记录采集的工具版本字符串，拒绝控制字符与可疑凭据形态。
    #[allow(dead_code)]
    pub fn with_tool_version(mut self, version: impl Into<String>) -> Result<Self> {
        let raw = version.into();
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > 256
            || trimmed.chars().any(char::is_control)
            || trimmed.contains("://")
            || trimmed.contains('@')
        {
            return Err(invalid("工具版本字符串无效或包含非安全字符"));
        }
        self.tool_version = Some(trimmed.to_owned());
        Ok(self)
    }
}

/// 兼容性判定结论。
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CompatibilityStatus {
    Eligible,
    Rebuild,
    Blocked,
    Unknown,
}

impl CompatibilityStatus {
    fn severity(self) -> u8 {
        match self {
            Self::Eligible => 0,
            Self::Unknown => 1,
            Self::Rebuild => 2,
            Self::Blocked => 3,
        }
    }

    fn merge(self, other: Self) -> Self {
        if other.severity() > self.severity() {
            other
        } else {
            self
        }
    }
}

/// 兼容性评估结果及逐项依据。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompatibilityResult {
    pub status: CompatibilityStatus,
    pub reasons: Vec<String>,
    pub checked_rules: Vec<String>,
}

fn tool_for_kind(kind: &str) -> Option<String> {
    let name = match kind {
        "cargo" => "cargo",
        "npm" => "npm",
        "pnpm" => "pnpm",
        "yarn" => "yarn",
        "nsh" => "node",
        "dotnet" => "dotnet",
        "maven" => "mvn",
        "gradle" => "gradle",
        "python" => "python",
        "cmake" => "cmake",
        "go" => "go",
        _ => return None,
    };
    Some(name.to_owned())
}

fn lock_candidates_for_kind(kind: &str) -> &'static [&'static str] {
    match kind {
        "cargo" | "nsh" => &["Cargo.lock", "rust-toolchain.toml", "rust-toolchain"],
        "npm" | "pnpm" | "yarn" | "node" | "ambiguous" => &[
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "pnpm-workspace.yaml",
        ],
        "dotnet" => &[
            "packages.lock.json",
            "global.json",
            "Directory.Packages.props",
        ],
        "maven" => &["pom.xml"],
        "gradle" => &["gradle.lockfile", "gradle/libs.versions.toml"],
        "python" => &["pyproject.toml", "poetry.lock", "uv.lock"],
        "cmake" => &["CMakeLists.txt", "CMakePresets.json"],
        "go" => &["go.mod", "go.sum"],
        _ => &[
            "Cargo.lock",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
        ],
    }
}

fn workspace_lock_candidates_for_kind(kind: &str) -> &'static [&'static str] {
    match kind {
        "cargo" | "nsh" => &["Cargo.lock", "rust-toolchain.toml", "rust-toolchain"],
        "npm" | "pnpm" | "yarn" | "node" | "ambiguous" => &[
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "pnpm-workspace.yaml",
        ],
        "dotnet" => &["global.json", "Directory.Packages.props"],
        _ => &[],
    }
}

fn collect_lock_file(
    repo: &Repo,
    root: &str,
    name: &str,
    lock_files: &mut BTreeMap<String, String>,
) -> Result<()> {
    if !regular(repo, root, name) {
        return Ok(());
    }
    let rel = join(root, name);
    if lock_files.contains_key(&rel) {
        return Ok(());
    }
    if check_sensitive(Path::new(&rel)).is_err() {
        return Ok(());
    }
    let content = repo.blob(&rel)?;
    lock_files.insert(rel, digest(&content));
    Ok(())
}

/// 从 Git 目标树只读采集项目与任务的构建事实，不执行任何外部仓库脚本。
#[allow(dead_code)]
pub(crate) fn collect_facts(
    repo: &Repo,
    project: &Project,
    spec: Option<&Task>,
    outputs: &[String],
) -> Result<BuildFacts> {
    let mut lock_files = BTreeMap::new();
    for name in lock_candidates_for_kind(&project.kind) {
        collect_lock_file(repo, &project.root, name, &mut lock_files)?;
    }
    if project.root != "." {
        for name in workspace_lock_candidates_for_kind(&project.kind) {
            collect_lock_file(repo, ".", name, &mut lock_files)?;
        }
    }

    let config_digest = if regular(repo, ".", ".yug-workspace.toml") {
        Some(digest(&repo.blob(".yug-workspace.toml")?))
    } else {
        None
    };

    let command = match spec {
        Some(t) if matches_task(project, &t.command) => t.command.clone(),
        Some(_) => vec![],
        None => suggest(project, repo),
    };

    let mut normalized_outputs: Vec<String> = outputs
        .iter()
        .map(|s| s.replace('\\', "/").trim_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    normalized_outputs.sort();
    normalized_outputs.dedup();

    Ok(BuildFacts {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        tool: tool_for_kind(&project.kind),
        tool_version: None,
        lock_files,
        config_digest,
        command,
        outputs: normalized_outputs,
    })
}

fn diff_lock_files(
    target: &BTreeMap<String, String>,
    baseline: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut all_keys = BTreeSet::new();
    all_keys.extend(target.keys().cloned());
    all_keys.extend(baseline.keys().cloned());

    let mut diffs = vec![];
    for key in all_keys {
        match (target.get(&key), baseline.get(&key)) {
            (Some(t), Some(b)) if t != b => {
                diffs.push(format!("锁文件内容已变更：{key}"));
            }
            (Some(_), None) => {
                diffs.push(format!("目标新增受控锁文件：{key}"));
            }
            (None, Some(_)) => {
                diffs.push(format!("目标移除了基线锁文件：{key}"));
            }
            _ => {}
        }
    }
    diffs
}

/// 按指定规则核对目标与基线的构建事实兼容性。
/// 锁文件或平台不一致判为 Rebuild；缺失必要事实时保守判为 Unknown，绝不冒充 Eligible。
#[allow(dead_code)]
pub(crate) fn evaluate_compatibility(
    target: &BuildFacts,
    baseline: &BuildFacts,
    rules: &[String],
) -> CompatibilityResult {
    let default_rules = [
        "platform".to_owned(),
        "lock_graph".to_owned(),
        "flags".to_owned(),
    ];
    let active_rules: &[String] = if rules.is_empty() {
        &default_rules
    } else {
        rules
    };

    let mut status = CompatibilityStatus::Eligible;
    let mut reasons = vec![];
    let mut checked_rules = Vec::with_capacity(active_rules.len());

    for rule in active_rules {
        checked_rules.push(rule.clone());
        match rule.as_str() {
            "platform" => {
                if target.os.is_empty()
                    || baseline.os.is_empty()
                    || target.arch.is_empty()
                    || baseline.arch.is_empty()
                {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少平台事实（OS 或架构），无法确认平台兼容".into());
                } else if target.os != baseline.os || target.arch != baseline.arch {
                    status = status.merge(CompatibilityStatus::Rebuild);
                    reasons.push(format!(
                        "平台不一致：目标 {}/{} 与基线 {}/{} 不匹配",
                        target.os, target.arch, baseline.os, baseline.arch
                    ));
                }
            }
            "lock_graph" => {
                if target.lock_files.is_empty() || baseline.lock_files.is_empty() {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少受控锁文件摘要，无法确认依赖图一致".into());
                } else if target.lock_files != baseline.lock_files {
                    status = status.merge(CompatibilityStatus::Rebuild);
                    reasons.extend(diff_lock_files(&target.lock_files, &baseline.lock_files));
                }
            }
            "toolchain" => match (&target.tool, &baseline.tool) {
                (None, _) | (_, None) => {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少工具名称事实，无法确认工具链一致".into());
                }
                (Some(t), Some(b)) if t != b => {
                    status = status.merge(CompatibilityStatus::Rebuild);
                    reasons.push(format!("构建工具不一致：目标 {t} 与基线 {b} 不匹配"));
                }
                _ => match (&target.tool_version, &baseline.tool_version) {
                    (None, _) | (_, None) => {
                        status = status.merge(CompatibilityStatus::Unknown);
                        reasons.push("缺少工具链版本事实，无法确认工具版本兼容".into());
                    }
                    (Some(t), Some(b)) if t != b => {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push(format!("工具链版本不一致：目标 {t} 与基线 {b} 不匹配"));
                    }
                    _ => {}
                },
            },
            "flags" => {
                if target.command.is_empty() || baseline.command.is_empty() {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少白名单构建命令参数事实，无法确认构建参数一致".into());
                } else {
                    if target.command != baseline.command {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push(format!(
                            "构建命令或参数不一致：目标 {:?} 与基线 {:?} 不匹配",
                            target.command, baseline.command
                        ));
                    }
                    if !target.outputs.is_empty()
                        && !baseline.outputs.is_empty()
                        && target.outputs != baseline.outputs
                    {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push(format!(
                            "规划输出根不一致：目标 {:?} 与基线 {:?} 不匹配",
                            target.outputs, baseline.outputs
                        ));
                    }
                }
            }
            "install_options" => {
                if target.command.is_empty() || baseline.command.is_empty() {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少安装命令参数事实，无法确认安装选项一致".into());
                } else {
                    if target.command != baseline.command {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("安装命令与选项不一致，须重新安装".into());
                    }
                    if target.config_digest != baseline.config_digest {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("工作空间项目配置摘要已变更".into());
                    }
                }
            }
            "sdk" => {
                let target_global = target
                    .lock_files
                    .iter()
                    .find(|(k, _)| k.ends_with("global.json"))
                    .map(|(_, v)| v);
                let base_global = baseline
                    .lock_files
                    .iter()
                    .find(|(k, _)| k.ends_with("global.json"))
                    .map(|(_, v)| v);
                let has_version = target.tool_version.is_some() && baseline.tool_version.is_some();
                let has_global = target_global.is_some() && base_global.is_some();
                if !has_version && !has_global {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少 SDK 版本与 global.json 事实，无法确认 SDK 兼容".into());
                } else {
                    if has_version && target.tool_version != baseline.tool_version {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("SDK 版本不一致".into());
                    }
                    if target_global != base_global {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("global.json 指定的 SDK 配置已变更".into());
                    }
                }
            }
            "tfm" => {
                status = status.merge(CompatibilityStatus::Unknown);
                reasons.push("未采集目标框架（TFM）事实，保守降级为 unknown".into());
            }
            "project_graph" => {
                if target.lock_files.is_empty()
                    && baseline.lock_files.is_empty()
                    && target.config_digest.is_none()
                    && baseline.config_digest.is_none()
                {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少项目依赖图摘要事实".into());
                } else {
                    if target.lock_files != baseline.lock_files {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.extend(diff_lock_files(&target.lock_files, &baseline.lock_files));
                    }
                    if target.config_digest != baseline.config_digest {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("项目配置摘要已变更".into());
                    }
                }
            }
            unknown => {
                status = status.merge(CompatibilityStatus::Blocked);
                reasons.push(format!("包含未支持的兼容性检查维度：{unknown}"));
            }
        }
    }

    CompatibilityResult {
        status,
        reasons,
        checked_rules,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Options;
    use std::process::Command;

    fn sample_facts() -> BuildFacts {
        let mut lock_files = BTreeMap::new();
        lock_files.insert("Cargo.lock".into(), "aaa111".into());
        BuildFacts {
            os: "windows".into(),
            arch: "x86_64".into(),
            tool: Some("cargo".into()),
            tool_version: Some("cargo 1.85.0".into()),
            lock_files,
            config_digest: Some("cfg111".into()),
            command: vec!["cargo".into(), "build".into(), "--release".into()],
            outputs: vec!["target".into()],
        }
    }

    fn git_run(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn compatibility_eligible_when_all_facts_match() {
        let target = sample_facts();
        let baseline = sample_facts();
        let rules = vec![
            "platform".into(),
            "lock_graph".into(),
            "toolchain".into(),
            "flags".into(),
        ];
        let res = evaluate_compatibility(&target, &baseline, &rules);
        assert_eq!(res.status, CompatibilityStatus::Eligible);
        assert!(res.reasons.is_empty());
        assert_eq!(res.checked_rules, rules);
    }

    #[test]
    fn compatibility_rebuild_on_lock_change() {
        let mut target = sample_facts();
        let baseline = sample_facts();
        target
            .lock_files
            .insert("Cargo.lock".into(), "bbb222".into());
        let res = evaluate_compatibility(&target, &baseline, &["lock_graph".into()]);
        assert_eq!(res.status, CompatibilityStatus::Rebuild);
        assert!(res.reasons.iter().any(|r| r.contains("Cargo.lock")));
    }

    #[test]
    fn compatibility_rebuild_on_platform_change() {
        let mut target = sample_facts();
        let baseline = sample_facts();
        target.arch = "aarch64".into();
        let res = evaluate_compatibility(&target, &baseline, &["platform".into()]);
        assert_eq!(res.status, CompatibilityStatus::Rebuild);
        assert!(res.reasons.iter().any(|r| r.contains("aarch64")));
    }

    #[test]
    fn compatibility_unknown_when_required_facts_missing() {
        let mut target = sample_facts();
        let mut baseline = sample_facts();
        target.tool_version = None;
        baseline.tool_version = None;
        let res =
            evaluate_compatibility(&target, &baseline, &["platform".into(), "toolchain".into()]);
        assert_eq!(res.status, CompatibilityStatus::Unknown);
        assert!(res.reasons.iter().any(|r| r.contains("工具链版本")));

        // 缺失锁文件时也不得冒充 Eligible
        target.lock_files.clear();
        let res_lock = evaluate_compatibility(&target, &baseline, &["lock_graph".into()]);
        assert_eq!(res_lock.status, CompatibilityStatus::Unknown);
    }

    #[test]
    fn compatibility_severity_precedence() {
        let mut target = sample_facts();
        let baseline = sample_facts();
        target.tool_version = None; // Unknown
        target.os = "linux".into(); // Rebuild
        let res =
            evaluate_compatibility(&target, &baseline, &["toolchain".into(), "platform".into()]);
        assert_eq!(res.status, CompatibilityStatus::Rebuild);
        assert_eq!(res.reasons.len(), 2);

        let blocked = evaluate_compatibility(&target, &baseline, &["nonexistent_rule".into()]);
        assert_eq!(blocked.status, CompatibilityStatus::Blocked);
    }

    #[test]
    fn build_facts_serde_and_tool_version_validation() {
        let facts = sample_facts().with_tool_version("cargo 1.86.0").unwrap();
        let json = serde_json::to_string(&facts).unwrap();
        assert!(json.contains("\"toolVersion\""));
        assert!(json.contains("\"lockFiles\""));
        let roundtrip: BuildFacts = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, facts);

        assert!(sample_facts().with_tool_version("bad\nline").is_err());
        assert!(
            sample_facts()
                .with_tool_version("https://token@example.com")
                .is_err()
        );
    }

    #[test]
    fn collect_facts_reads_git_tree_without_executing_scripts() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git_run(dir, &["init", "-b", "main"]);
        git_run(dir, &["config", "user.name", "Test"]);
        git_run(dir, &["config", "user.email", "test@example.com"]);
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("Cargo.lock"), "version = 3\n").unwrap();
        let cfg_text = "version = 1\n[workspace]\ntasks = [\"build\"]\n[[task]]\nid = \"build\"\nroot = \".\"\ncommand = [\"cargo\", \"build\", \"--release\"]\ninherit = [\"target\"]\n";
        std::fs::write(dir.join(".yug-workspace.toml"), cfg_text).unwrap();
        git_run(dir, &["add", "."]);
        git_run(dir, &["commit", "-m", "init"]);

        // 即使工作区磁盘上的 Cargo.lock 被脏改，collect_facts 也只读目标提交的 Git 树。
        std::fs::write(dir.join("Cargo.lock"), "dirty working tree content\n").unwrap();

        let repo = Repo::load(&Options {
            repo: dir.to_path_buf(),
            ..Options::default()
        })
        .unwrap();
        let projects = super::super::discover(&repo).unwrap();
        let cargo = projects.iter().find(|p| p.kind == "cargo").unwrap();
        let mut tasks = vec![];
        let mut warnings = vec![];
        let parsed =
            super::super::parse_full_config(&repo, true, &mut tasks, &mut warnings).unwrap();
        let spec = parsed.tasks.first();
        let facts = collect_facts(&repo, cargo, spec, &["target".into()]).unwrap();

        assert_eq!(facts.os, std::env::consts::OS);
        assert_eq!(facts.arch, std::env::consts::ARCH);
        assert_eq!(facts.tool.as_deref(), Some("cargo"));
        assert_eq!(facts.tool_version, None);
        assert_eq!(
            facts.lock_files.get("Cargo.lock").map(String::as_str),
            Some(digest("version = 3").as_str())
        );
        assert_eq!(
            facts.config_digest.as_deref(),
            Some(digest(cfg_text.trim_end_matches(['\r', '\n'])).as_str())
        );
        assert_eq!(facts.command, vec!["cargo", "build", "--release"]);
        assert_eq!(facts.outputs, vec!["target"]);
    }
}
