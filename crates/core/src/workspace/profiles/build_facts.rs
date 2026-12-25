use super::{Project, Task, check_sensitive, join, matches_task, regular, suggest};
use crate::{
    Result,
    workspace::{Repo, digest, invalid},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// 构建事实的来源可信度，显式区分真实观测、受控声明与工具推断建议，防止建议配置冒充构建事实。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FactProvenance {
    /// 来自实际构建执行或外部可信运行时的真实观测。
    Observed,
    /// 来自受控版本库配置（如受信任 `.yug-workspace.toml`、`rust-toolchain.toml`、`global.json`）的显式声明。
    Declared,
    /// 仅由工具按项目类型推断出的建议值，未经构建观测或显式声明确认，不可直接作为已验证事实通过严格校验。
    Suggested,
    /// 来源未知或缺失（也是旧版 JSON 缺少来源字段时的保守默认值）。
    #[default]
    Unknown,
}

impl FactProvenance {
    pub fn is_verified(self) -> bool {
        matches!(self, Self::Observed | Self::Declared)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Declared => "declared",
            Self::Suggested => "suggested",
            Self::Unknown => "unknown",
        }
    }
}

/// 缓存输出目录的语义分类，由各技术栈 Profile 规则产出。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CacheRootSemantics {
    /// 编译中间产物与构建输出目录（如 Cargo `target`、NSH `.nsh/out`、CMake `build`）。
    BuildArtifacts,
    /// 依赖安装树或包存储目录（如 `node_modules`、`.venv`）。
    DependencyStore,
    /// 框架/元信息辅助缓存目录（如 NSH `.nsh/rust-describe`）。
    FrameworkCache,
    /// 同时包含依赖与构建输出的混合目录。
    Mixed,
    /// 语义未明确分类。
    #[default]
    Unknown,
}

/// 跨提交缓存复用层级模型。
/// 注意：`workspace create --baseline` 仍强制同提交严格校验，不默认开放跨提交自动复用。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ReuseTier {
    /// 仅允许同一提交（Exact Commit）严格匹配复用。
    SameCommitStrict,
    /// 仅在显式 `--match compatible` 等兼容评估路径下，且锁文件/平台/配置均验证一致时允许跨提交复用。
    CrossCommitCompatible,
    /// 依赖变更后的局部增量复用（仅作策略模型声明，当前不自动开放）。
    PartialAfterDepChange,
    /// 未经充分验证的技术栈默认保守采用冷构建策略，不开放自动跨提交复用。
    #[default]
    ColdBuild,
}

/// 每个技术栈 Profile 独立的兼容性策略描述。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StackCompatibilityPolicy {
    pub stack: String,
    pub default_cross_commit_tier: ReuseTier,
    pub allow_explicit_cross_commit: bool,
    pub required_rules: Vec<String>,
    pub rationale: String,
}

/// 返回各技术栈 Profile 独立的跨提交兼容性策略。
/// 未经验证的技术栈默认保守为 `ReuseTier::ColdBuild` 且禁止跨提交自动复用。
pub fn stack_compatibility_policy(kind: &str) -> StackCompatibilityPolicy {
    match kind {
        "cargo" => StackCompatibilityPolicy {
            stack: "cargo".into(),
            default_cross_commit_tier: ReuseTier::CrossCommitCompatible,
            allow_explicit_cross_commit: true,
            required_rules: vec![
                "platform".into(),
                "lock_graph".into(),
                "workspace_config".into(),
            ],
            rationale: "Cargo target 增量缓存由 Cargo 自行根据源码指纹重编变更 crate；在平台、受控锁文件与工作区构建配置一致时，允许在显式兼容模式下跨提交复用。".into(),
        },
        "nsh" => StackCompatibilityPolicy {
            stack: "nsh".into(),
            default_cross_commit_tier: ReuseTier::CrossCommitCompatible,
            allow_explicit_cross_commit: true,
            required_rules: vec![
                "platform".into(),
                "lock_graph".into(),
                "workspace_config".into(),
            ],
            rationale: "NSH 构建缓存在平台、受控锁文件与工作区构建配置一致时，允许在显式兼容模式下跨提交复用。".into(),
        },
        "npm" | "pnpm" | "yarn" => StackCompatibilityPolicy {
            stack: kind.into(),
            default_cross_commit_tier: ReuseTier::SameCommitStrict,
            allow_explicit_cross_commit: false,
            required_rules: vec![
                "platform".into(),
                "lock_graph".into(),
                "workspace_config".into(),
            ],
            rationale: "Node 依赖安装树（含脚本钩子与 pnpm 联接元数据）默认仅支持同提交严格复用，不开放跨提交自动复用。".into(),
        },
        "dotnet" => StackCompatibilityPolicy {
            stack: "dotnet".into(),
            default_cross_commit_tier: ReuseTier::SameCommitStrict,
            allow_explicit_cross_commit: false,
            required_rules: vec!["platform".into(), "sdk".into(), "project_graph".into()],
            rationale: ".NET 构建缓存依赖 SDK 与目标框架（TFM）等完整事实，当前保守限制为同提交复用，不开放跨提交自动复用。".into(),
        },
        other => StackCompatibilityPolicy {
            stack: other.into(),
            default_cross_commit_tier: ReuseTier::ColdBuild,
            allow_explicit_cross_commit: false,
            required_rules: vec!["platform".into(), "lock_graph".into()],
            rationale: "未经充分验证的技术栈默认保守采用冷构建策略，不开放自动跨提交缓存继承。".into(),
        },
    }
}

/// 用于构建兼容性判定的只读事实摘要，不记录凭据或环境变量全集。
/// 新增字段均带 `#[serde(default)]`，保持对旧版 Baseline JSON 记录的向后兼容反序列化。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BuildFacts {
    pub os: String,
    pub arch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_version: Option<String>,
    #[serde(default)]
    pub tool_version_source: FactProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toolchain_fingerprint: Option<String>,
    #[serde(default)]
    pub lock_files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependency_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_config_digest: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub workspace_config_files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_configuration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_profile: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cache_semantics: BTreeMap<String, CacheRootSemantics>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub key_env_vars: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_fingerprint: Option<String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub command_source: FactProvenance,
    #[serde(default)]
    pub outputs: Vec<String>,
}

fn validate_safe_fact_value(raw: &str, max_len: usize, label: &str) -> Result<String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.is_empty()
        || trimmed.len() > max_len
        || trimmed.chars().any(char::is_control)
        || trimmed.contains("://")
        || trimmed.contains('@')
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("apikey")
        || lower.contains("api_key")
    {
        return Err(invalid(&format!("{label}无效或包含非安全字符")));
    }
    Ok(trimmed.to_owned())
}

impl BuildFacts {
    /// 注入经外部可信构建记录实际观测到的工具版本字符串，拒绝控制字符与可疑凭据形态。
    #[allow(dead_code)]
    pub fn with_tool_version(mut self, version: impl Into<String>) -> Result<Self> {
        let raw = version.into();
        let trimmed = validate_safe_fact_value(&raw, 256, "工具版本字符串")?;
        self.tool_version = Some(trimmed);
        self.tool_version_source = FactProvenance::Observed;
        self.recompute_toolchain_fingerprint();
        Ok(self)
    }

    /// 注入经外部构建执行实际观测到的构建命令，标记来源为 `FactProvenance::Observed`。
    #[allow(dead_code)]
    pub fn with_observed_command(mut self, command: Vec<String>) -> Result<Self> {
        if command.is_empty() {
            return Err(invalid("已观测构建命令不能为空"));
        }
        for arg in &command {
            validate_safe_fact_value(arg, 256, "构建命令参数")?;
        }
        self.command = command;
        self.command_source = FactProvenance::Observed;
        if let Some(stack) = self.stack.as_deref() {
            self.build_configuration = extract_build_configuration(
                stack,
                &self.command,
                self.command_source,
                &self.key_env_vars,
            );
            if let Some(target) =
                extract_target_from_command(stack, &self.command, self.command_source)
            {
                self.build_target = Some(target);
            }
        }
        Ok(self)
    }

    fn recompute_toolchain_fingerprint(&mut self) {
        self.toolchain_fingerprint = compute_toolchain_fingerprint(
            self.tool.as_deref(),
            self.tool_version.as_deref(),
            self.tool_version_source,
            &self.lock_files,
            &self.workspace_config_files,
        );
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

/// 各技术栈受控非敏感构建配置文件白名单。
/// 注意：`.npmrc`、`credentials.toml`、`.env*` 等可能包含认证 Token 的文件由 `check_sensitive` 强制排除，严禁采集。
fn workspace_config_candidates_for_kind(kind: &str) -> &'static [&'static str] {
    match kind {
        "cargo" | "nsh" => &[
            ".cargo/config.toml",
            ".cargo/config",
            "rust-toolchain.toml",
            "rust-toolchain",
        ],
        "npm" | "pnpm" | "yarn" | "node" | "ambiguous" => {
            &["pnpm-workspace.yaml", ".nvmrc", ".node-version"]
        }
        "dotnet" => &[
            "global.json",
            "Directory.Build.props",
            "Directory.Build.targets",
            "Directory.Packages.props",
        ],
        "gradle" => &["gradle/libs.versions.toml"],
        "cmake" => &["CMakePresets.json"],
        "go" => &["go.work"],
        _ => &[],
    }
}

/// 各技术栈允许采集的非敏感构建环境变量白名单（严禁采集凭据、Token 或全量环境）。
fn env_allowlist_for_kind(kind: &str) -> &'static [&'static str] {
    match kind {
        "cargo" | "nsh" => &[
            "CARGO_BUILD_TARGET",
            "CARGO_INCREMENTAL",
            "CARGO_PROFILE_RELEASE_LTO",
            "CARGO_PROFILE_RELEASE_OPT_LEVEL",
            "RUSTUP_TOOLCHAIN",
        ],
        "npm" | "pnpm" | "yarn" | "node" => &["NODE_ENV"],
        "dotnet" => &["DOTNET_ENVIRONMENT"],
        "cmake" => &["CMAKE_BUILD_TYPE", "CMAKE_GENERATOR"],
        "go" => &["GOOS", "GOARCH", "CGO_ENABLED"],
        _ => &[],
    }
}

fn is_toolchain_decl_file(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    matches!(
        base,
        "rust-toolchain.toml" | "rust-toolchain" | "global.json" | ".nvmrc" | ".node-version"
    )
}

fn cache_semantics_for_output(
    kind: &str,
    full_output: &str,
    project_root: &str,
) -> CacheRootSemantics {
    let rel = if project_root != "." {
        full_output
            .strip_prefix(project_root)
            .and_then(|s| s.strip_prefix('/'))
            .unwrap_or(full_output)
    } else {
        full_output
    };
    let lower = rel.to_ascii_lowercase();
    match kind {
        "cargo" => CacheRootSemantics::BuildArtifacts,
        "nsh" => match lower.as_str() {
            "target" | ".nsh/out" => CacheRootSemantics::BuildArtifacts,
            ".nsh/rust-describe" => CacheRootSemantics::FrameworkCache,
            _ => CacheRootSemantics::Unknown,
        },
        "npm" | "pnpm" | "yarn" | "node" => {
            if lower == "node_modules" || lower.ends_with("/node_modules") {
                CacheRootSemantics::DependencyStore
            } else {
                CacheRootSemantics::FrameworkCache
            }
        }
        "dotnet" | "maven" | "gradle" | "cmake" | "go" => CacheRootSemantics::BuildArtifacts,
        "python" => {
            if lower == ".venv" || lower.ends_with("/.venv") {
                CacheRootSemantics::DependencyStore
            } else {
                CacheRootSemantics::Unknown
            }
        }
        _ => CacheRootSemantics::Unknown,
    }
}

fn collect_controlled_file(
    repo: &Repo,
    root: &str,
    name: &str,
    out: &mut BTreeMap<String, String>,
) -> Result<()> {
    if !regular(repo, root, name) {
        return Ok(());
    }
    let rel = join(root, name);
    if out.contains_key(&rel) {
        return Ok(());
    }
    if check_sensitive(Path::new(&rel)).is_err() {
        return Ok(());
    }
    let content = repo.blob(&rel)?;
    out.insert(rel, digest(&content));
    Ok(())
}

fn hash_map_entries(tag: &str, entries: &BTreeMap<String, String>) -> Option<String> {
    if entries.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(tag.as_bytes());
    hasher.update(b"\0");
    for (k, v) in entries {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\0");
    }
    Some(format!("{:x}", hasher.finalize()))
}

fn compute_dependency_fingerprint(lock_files: &BTreeMap<String, String>) -> Option<String> {
    let dep_entries: BTreeMap<String, String> = lock_files
        .iter()
        .filter(|(k, _)| !is_toolchain_decl_file(k))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    hash_map_entries("dep-lock-v1", &dep_entries)
}

fn compute_toolchain_fingerprint(
    tool: Option<&str>,
    tool_version: Option<&str>,
    tool_version_source: FactProvenance,
    lock_files: &BTreeMap<String, String>,
    workspace_config_files: &BTreeMap<String, String>,
) -> Option<String> {
    let mut decl_files = BTreeMap::new();
    for (k, v) in lock_files.iter().chain(workspace_config_files.iter()) {
        if is_toolchain_decl_file(k) {
            decl_files.insert(k.clone(), v.clone());
        }
    }
    let verified_version = tool_version.filter(|_| tool_version_source.is_verified());
    if verified_version.is_none() && decl_files.is_empty() {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"toolchain-v1\0");
    hasher.update(tool.unwrap_or("unknown").as_bytes());
    hasher.update(b"\0");
    if let Some(ver) = verified_version {
        hasher.update(tool_version_source.label().as_bytes());
        hasher.update(b":");
        hasher.update(ver.as_bytes());
        hasher.update(b"\0");
    }
    for (k, v) in decl_files {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\0");
    }
    Some(format!("{:x}", hasher.finalize()))
}

/// 仅从受控版本库声明文件提取显式工具链版本（绝不执行仓库脚本，也绝不编造未声明版本）。
fn extract_declared_tool_version(repo: &Repo, project: &Project) -> Result<Option<String>> {
    let roots: Vec<&str> = if project.root == "." {
        vec!["."]
    } else {
        vec![project.root.as_str(), "."]
    };

    match project.kind.as_str() {
        "cargo" | "nsh" => {
            for r in &roots {
                if regular(repo, r, "rust-toolchain.toml") {
                    let raw = repo.blob(&join(r, "rust-toolchain.toml"))?;
                    if let Ok(val) = toml::from_str::<toml::Value>(&raw)
                        && let Some(ch) = val
                            .get("toolchain")
                            .and_then(|t| t.get("channel"))
                            .and_then(toml::Value::as_str)
                        && let Ok(clean) = validate_safe_fact_value(ch, 128, "rust-toolchain")
                    {
                        return Ok(Some(format!("rust:{clean}")));
                    }
                }
                if regular(repo, r, "rust-toolchain") {
                    let raw = repo.blob(&join(r, "rust-toolchain"))?;
                    if let Some(first_line) = raw.lines().find(|l| !l.trim().is_empty())
                        && let Ok(clean) =
                            validate_safe_fact_value(first_line, 128, "rust-toolchain")
                    {
                        return Ok(Some(format!("rust:{clean}")));
                    }
                }
            }
            Ok(None)
        }
        "npm" | "pnpm" | "yarn" | "node" => {
            if regular(repo, &project.root, "package.json") {
                let raw = repo.blob(&join(&project.root, "package.json"))?;
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                    && let Some(pm) = val
                        .get("packageManager")
                        .and_then(serde_json::Value::as_str)
                {
                    let trimmed = pm.trim();
                    if !trimmed.is_empty()
                        && trimmed.len() <= 128
                        && !trimmed.chars().any(char::is_control)
                        && !trimmed.contains("://")
                    {
                        return Ok(Some(trimmed.to_owned()));
                    }
                }
            }
            Ok(None)
        }
        "dotnet" => {
            for r in &roots {
                if regular(repo, r, "global.json") {
                    let raw = repo.blob(&join(r, "global.json"))?;
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                        && let Some(ver) = val
                            .get("sdk")
                            .and_then(|s| s.get("version"))
                            .and_then(serde_json::Value::as_str)
                        && let Ok(clean) = validate_safe_fact_value(ver, 128, "global.json sdk")
                    {
                        return Ok(Some(format!("dotnet:{clean}")));
                    }
                }
            }
            Ok(None)
        }
        "go" => {
            if regular(repo, &project.root, "go.mod") {
                let raw = repo.blob(&join(&project.root, "go.mod"))?;
                let mut go_ver = None;
                for line in raw.lines() {
                    let trimmed = line.trim();
                    if let Some(tc) = trimmed.strip_prefix("toolchain ")
                        && let Ok(clean) = validate_safe_fact_value(tc, 64, "go toolchain")
                    {
                        return Ok(Some(clean));
                    }
                    if let Some(v) = trimmed.strip_prefix("go ")
                        && let Ok(clean) = validate_safe_fact_value(v, 64, "go version")
                    {
                        go_ver = Some(format!("go{clean}"));
                    }
                }
                return Ok(go_ver);
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn extract_build_configuration(
    kind: &str,
    command: &[String],
    command_source: FactProvenance,
    key_env_vars: &BTreeMap<String, String>,
) -> Option<String> {
    if command_source.is_verified() {
        let args: Vec<&str> = command.iter().map(String::as_str).collect();
        match kind {
            "cargo" => {
                if args.contains(&"--release") {
                    return Some("release".into());
                }
                for pair in args.windows(2) {
                    if pair[0] == "--profile" && !pair[1].is_empty() {
                        return Some(pair[1].to_owned());
                    }
                }
                if args.len() >= 2 && args[0] == "cargo" && args[1] == "build" {
                    return Some("dev".into());
                }
            }
            "cmake" => {
                for pair in args.windows(2) {
                    if pair[0] == "--config" && !pair[1].is_empty() {
                        return Some(pair[1].to_owned());
                    }
                }
            }
            "dotnet" => {
                for pair in args.windows(2) {
                    if (pair[0] == "-c" || pair[0] == "--configuration") && !pair[1].is_empty() {
                        return Some(pair[1].to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    match kind {
        "cmake" => key_env_vars.get("CMAKE_BUILD_TYPE").cloned(),
        "npm" | "pnpm" | "yarn" | "node" => key_env_vars.get("NODE_ENV").cloned(),
        "dotnet" => key_env_vars.get("DOTNET_ENVIRONMENT").cloned(),
        _ => None,
    }
}

fn extract_target_from_command(
    kind: &str,
    command: &[String],
    command_source: FactProvenance,
) -> Option<String> {
    if !command_source.is_verified() {
        return None;
    }
    if matches!(kind, "cargo" | "nsh") {
        for pair in command.windows(2) {
            if pair[0] == "--target" && !pair[1].is_empty() {
                return Some(pair[1].clone());
            }
        }
    }
    None
}

fn extract_build_target(
    repo: &Repo,
    project: &Project,
    command: &[String],
    command_source: FactProvenance,
    key_env_vars: &BTreeMap<String, String>,
) -> Result<Option<String>> {
    if let Some(t) = extract_target_from_command(&project.kind, command, command_source) {
        return Ok(Some(t));
    }
    match project.kind.as_str() {
        "cargo" | "nsh" => {
            if let Some(env_target) = key_env_vars.get("CARGO_BUILD_TARGET") {
                return Ok(Some(env_target.clone()));
            }
            let roots: Vec<&str> = if project.root == "." {
                vec!["."]
            } else {
                vec![project.root.as_str(), "."]
            };
            for r in roots {
                for cfg_name in [".cargo/config.toml", ".cargo/config"] {
                    if regular(repo, r, cfg_name) {
                        let raw = repo.blob(&join(r, cfg_name))?;
                        if let Ok(val) = toml::from_str::<toml::Value>(&raw)
                            && let Some(t) = val
                                .get("build")
                                .and_then(|b| b.get("target"))
                                .and_then(toml::Value::as_str)
                            && let Ok(clean) =
                                validate_safe_fact_value(t, 128, "cargo build target")
                        {
                            return Ok(Some(clean));
                        }
                    }
                }
            }
            Ok(None)
        }
        "go" => {
            let goos = key_env_vars.get("GOOS");
            let goarch = key_env_vars.get("GOARCH");
            match (goos, goarch) {
                (Some(os), Some(arch)) => Ok(Some(format!("{os}/{arch}"))),
                (Some(os), None) => Ok(Some(os.clone())),
                (None, Some(arch)) => Ok(Some(arch.clone())),
                (None, None) => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

fn collect_safe_env_vars(
    kind: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    for &key in env_allowlist_for_kind(kind) {
        if let Some(raw) = lookup(key)
            && let Ok(clean) = validate_safe_fact_value(&raw, 128, key)
        {
            vars.insert(key.to_owned(), clean);
        }
    }
    vars
}

/// 从 Git 目标树只读采集项目与任务的构建事实，不执行任何外部仓库脚本。
#[allow(dead_code)]
pub(crate) fn collect_facts(
    repo: &Repo,
    project: &Project,
    spec: Option<&Task>,
    outputs: &[String],
) -> Result<BuildFacts> {
    collect_facts_with_context(repo, project, spec, outputs, None, &|k| {
        std::env::var(k).ok()
    })
}

/// 带缓存 profile 与可控环境变量查询器的构建事实采集。
pub(crate) fn collect_facts_with_context(
    repo: &Repo,
    project: &Project,
    spec: Option<&Task>,
    outputs: &[String],
    cache_profile: Option<&str>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<BuildFacts> {
    let mut lock_files = BTreeMap::new();
    for name in lock_candidates_for_kind(&project.kind) {
        collect_controlled_file(repo, &project.root, name, &mut lock_files)?;
    }
    if project.root != "." {
        for name in workspace_lock_candidates_for_kind(&project.kind) {
            collect_controlled_file(repo, ".", name, &mut lock_files)?;
        }
    }

    let mut workspace_config_files = BTreeMap::new();
    let config_digest = if regular(repo, ".", ".yug-workspace.toml") {
        let d = digest(&repo.blob(".yug-workspace.toml")?);
        workspace_config_files.insert(".yug-workspace.toml".into(), d.clone());
        Some(d)
    } else {
        None
    };
    for name in workspace_config_candidates_for_kind(&project.kind) {
        collect_controlled_file(repo, &project.root, name, &mut workspace_config_files)?;
        if project.root != "." {
            collect_controlled_file(repo, ".", name, &mut workspace_config_files)?;
        }
    }
    let workspace_config_digest = hash_map_entries("ws-config-v1", &workspace_config_files);

    // 严格区分声明命令与工具推断建议命令：未配置任务时绝不将 suggest() 标记为 Declared/Observed！
    let (command, command_source) = match spec {
        Some(t) if matches_task(project, &t.command) => {
            (t.command.clone(), FactProvenance::Declared)
        }
        Some(_) => (vec![], FactProvenance::Unknown),
        None => {
            let suggested = suggest(project, repo);
            if suggested.is_empty() {
                (vec![], FactProvenance::Unknown)
            } else {
                (suggested, FactProvenance::Suggested)
            }
        }
    };

    let mut normalized_outputs: Vec<String> = outputs
        .iter()
        .map(|s| s.replace('\\', "/").trim_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    normalized_outputs.sort();
    normalized_outputs.dedup();

    let mut cache_semantics = BTreeMap::new();
    for out in &normalized_outputs {
        cache_semantics.insert(
            out.clone(),
            cache_semantics_for_output(&project.kind, out, &project.root),
        );
    }

    let key_env_vars = collect_safe_env_vars(&project.kind, env_lookup);
    let env_fingerprint = hash_map_entries("env-v1", &key_env_vars);

    let tool = tool_for_kind(&project.kind);
    let (tool_version, tool_version_source) = match extract_declared_tool_version(repo, project)? {
        Some(ver) => (Some(ver), FactProvenance::Declared),
        None => (None, FactProvenance::Unknown),
    };
    let toolchain_fingerprint = compute_toolchain_fingerprint(
        tool.as_deref(),
        tool_version.as_deref(),
        tool_version_source,
        &lock_files,
        &workspace_config_files,
    );
    let dependency_fingerprint = compute_dependency_fingerprint(&lock_files);
    let build_configuration =
        extract_build_configuration(&project.kind, &command, command_source, &key_env_vars);
    let build_target =
        extract_build_target(repo, project, &command, command_source, &key_env_vars)?;

    Ok(BuildFacts {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        source_commit: Some(repo.oid.clone()),
        stack: Some(project.kind.clone()),
        tool,
        tool_version,
        tool_version_source,
        toolchain_fingerprint,
        lock_files,
        dependency_fingerprint,
        config_digest,
        workspace_config_digest,
        workspace_config_files,
        build_configuration,
        build_target,
        cache_profile: cache_profile.map(str::to_owned),
        cache_semantics,
        key_env_vars,
        env_fingerprint,
        command,
        command_source,
        outputs: normalized_outputs,
    })
}

fn diff_named_digests(
    kind_label: &str,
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
                diffs.push(format!("{kind_label}内容已变更：{key}"));
            }
            (Some(_), None) => {
                diffs.push(format!("目标新增受控{kind_label}：{key}"));
            }
            (None, Some(_)) => {
                diffs.push(format!("目标移除了基线{kind_label}：{key}"));
            }
            _ => {}
        }
    }
    diffs
}

/// 按指定规则核对目标与基线的构建事实兼容性。
/// 锁文件、平台或配置不一致判为 Rebuild；缺失必要事实或来源仅为 Suggested/Unknown 时保守判为 Unknown，绝不冒充 Eligible。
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
                } else {
                    if target.lock_files != baseline.lock_files {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.extend(diff_named_digests(
                            "锁文件",
                            &target.lock_files,
                            &baseline.lock_files,
                        ));
                    }
                    if let (Some(td), Some(bd)) = (
                        target.dependency_fingerprint.as_deref(),
                        baseline.dependency_fingerprint.as_deref(),
                    ) && td != bd
                    {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("依赖指纹不一致，须重新构建".into());
                    }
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
                _ => {
                    if let (Some(tf), Some(bf)) = (
                        target.toolchain_fingerprint.as_deref(),
                        baseline.toolchain_fingerprint.as_deref(),
                    ) && tf != bf
                    {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("工具链指纹不一致，须重新构建".into());
                    }
                    match (&target.tool_version, &baseline.tool_version) {
                        (Some(t), Some(b)) if t != b => {
                            status = status.merge(CompatibilityStatus::Rebuild);
                            reasons.push(format!("工具链版本不一致：目标 {t} 与基线 {b} 不匹配"));
                        }
                        (Some(_), Some(_))
                            if !target.tool_version_source.is_verified()
                                || !baseline.tool_version_source.is_verified() =>
                        {
                            status = status.merge(CompatibilityStatus::Unknown);
                            reasons.push(format!(
                                "工具链版本来源未经观测或声明验证（target={}, baseline={}），无法确认工具版本兼容",
                                target.tool_version_source.label(),
                                baseline.tool_version_source.label()
                            ));
                        }
                        (None, _) | (_, None) => {
                            status = status.merge(CompatibilityStatus::Unknown);
                            reasons.push("缺少工具链版本事实，无法确认工具版本兼容".into());
                        }
                        _ => {}
                    }
                }
            },
            "flags" => {
                if target.command.is_empty() || baseline.command.is_empty() {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少构建命令参数事实，无法确认构建参数一致".into());
                } else if !target.command_source.is_verified()
                    || !baseline.command_source.is_verified()
                {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push(format!(
                        "构建命令来源仅为推断建议或未知（target={}, baseline={}），不能作为已验证构建参数通过 flags 校验",
                        target.command_source.label(),
                        baseline.command_source.label()
                    ));
                } else {
                    if target.command != baseline.command {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push(format!(
                            "构建命令或参数不一致：目标 {:?} 与基线 {:?} 不匹配",
                            target.command, baseline.command
                        ));
                    }
                    if target.build_configuration != baseline.build_configuration {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push(format!(
                            "构建配置不一致：目标 {:?} 与基线 {:?} 不匹配",
                            target.build_configuration, baseline.build_configuration
                        ));
                    }
                    if target.build_target != baseline.build_target {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push(format!(
                            "构建目标不一致：目标 {:?} 与基线 {:?} 不匹配",
                            target.build_target, baseline.build_target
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
                    if target.key_env_vars != baseline.key_env_vars {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("受控关键构建环境变量已变更".into());
                    }
                }
            }
            "install_options" => {
                if target.command.is_empty() || baseline.command.is_empty() {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少安装命令参数事实，无法确认安装选项一致".into());
                } else if !target.command_source.is_verified()
                    || !baseline.command_source.is_verified()
                {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push(format!(
                        "安装命令来源仅为推断建议或未知（target={}, baseline={}），无法确认安装选项一致",
                        target.command_source.label(),
                        baseline.command_source.label()
                    ));
                } else {
                    if target.command != baseline.command {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("安装命令与选项不一致，须重新安装".into());
                    }
                    if target.config_digest != baseline.config_digest
                        || target.workspace_config_digest != baseline.workspace_config_digest
                    {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.push("工作空间项目配置摘要已变更".into());
                    }
                }
            }
            "workspace_config" => {
                if target.config_digest != baseline.config_digest {
                    status = status.merge(CompatibilityStatus::Rebuild);
                    reasons.push("工作空间配置文件 .yug-workspace.toml 摘要已变更".into());
                }
                if target.workspace_config_digest != baseline.workspace_config_digest {
                    status = status.merge(CompatibilityStatus::Rebuild);
                    let diffs = diff_named_digests(
                        "工作区配置",
                        &target.workspace_config_files,
                        &baseline.workspace_config_files,
                    );
                    if diffs.is_empty() {
                        reasons.push("工作区级构建配置摘要已变更".into());
                    } else {
                        reasons.extend(diffs);
                    }
                }
            }
            "env" => {
                if target.key_env_vars != baseline.key_env_vars
                    || target.env_fingerprint != baseline.env_fingerprint
                {
                    status = status.merge(CompatibilityStatus::Rebuild);
                    reasons.push("受控关键构建环境变量已变更".into());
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
                let has_verified_version = target.tool_version.is_some()
                    && baseline.tool_version.is_some()
                    && target.tool_version_source.is_verified()
                    && baseline.tool_version_source.is_verified();
                let has_global = target_global.is_some() && base_global.is_some();
                if !has_verified_version && !has_global {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons
                        .push("缺少已验证 SDK 版本与 global.json 事实，无法确认 SDK 兼容".into());
                } else {
                    if let (Some(t), Some(b)) = (&target.tool_version, &baseline.tool_version)
                        && t != b
                    {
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
                    && target.workspace_config_digest.is_none()
                    && baseline.workspace_config_digest.is_none()
                {
                    status = status.merge(CompatibilityStatus::Unknown);
                    reasons.push("缺少项目依赖图摘要事实".into());
                } else {
                    if target.lock_files != baseline.lock_files {
                        status = status.merge(CompatibilityStatus::Rebuild);
                        reasons.extend(diff_named_digests(
                            "锁文件",
                            &target.lock_files,
                            &baseline.lock_files,
                        ));
                    }
                    if target.config_digest != baseline.config_digest
                        || target.workspace_config_digest != baseline.workspace_config_digest
                    {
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
        let mut cache_semantics = BTreeMap::new();
        cache_semantics.insert("target".into(), CacheRootSemantics::BuildArtifacts);
        let mut workspace_config_files = BTreeMap::new();
        workspace_config_files.insert(".yug-workspace.toml".into(), "cfg111".into());
        BuildFacts {
            os: "windows".into(),
            arch: "x86_64".into(),
            source_commit: Some("0123456789abcdef".into()),
            stack: Some("cargo".into()),
            tool: Some("cargo".into()),
            tool_version: Some("cargo 1.85.0".into()),
            tool_version_source: FactProvenance::Observed,
            toolchain_fingerprint: Some("tc111".into()),
            lock_files: lock_files.clone(),
            dependency_fingerprint: compute_dependency_fingerprint(&lock_files),
            config_digest: Some("cfg111".into()),
            workspace_config_digest: hash_map_entries("ws-config-v1", &workspace_config_files),
            workspace_config_files,
            build_configuration: Some("release".into()),
            build_target: None,
            cache_profile: Some("lightweight".into()),
            cache_semantics,
            key_env_vars: BTreeMap::new(),
            env_fingerprint: None,
            command: vec!["cargo".into(), "build".into(), "--release".into()],
            command_source: FactProvenance::Declared,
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
            "workspace_config".into(),
            "env".into(),
        ];
        let res = evaluate_compatibility(&target, &baseline, &rules);
        assert_eq!(res.status, CompatibilityStatus::Eligible);
        assert!(res.reasons.is_empty());
        assert_eq!(res.checked_rules, rules);
    }

    #[test]
    fn suggested_or_unknown_command_never_passes_flags_as_eligible() {
        let mut target = sample_facts();
        let mut baseline = sample_facts();
        target.command_source = FactProvenance::Suggested;
        baseline.command_source = FactProvenance::Suggested;

        let res = evaluate_compatibility(&target, &baseline, &["flags".into()]);
        assert_eq!(res.status, CompatibilityStatus::Unknown);
        assert!(res.reasons.iter().any(|r| r.contains("suggested")));

        // 即使一侧为 Declared、另一侧为 Suggested，也不得冒充 Eligible
        target.command_source = FactProvenance::Declared;
        let mixed = evaluate_compatibility(&target, &baseline, &["flags".into()]);
        assert_eq!(mixed.status, CompatibilityStatus::Unknown);

        // Unknown 来源（如旧版记录缺少 commandSource）同样判为 Unknown
        baseline.command_source = FactProvenance::Unknown;
        let legacy = evaluate_compatibility(&target, &baseline, &["flags".into()]);
        assert_eq!(legacy.status, CompatibilityStatus::Unknown);

        // Observed 与 Declared 均属于已验证来源，命令与参数一致时判为 Eligible
        baseline.command_source = FactProvenance::Observed;
        let ok = evaluate_compatibility(&target, &baseline, &["flags".into()]);
        assert_eq!(ok.status, CompatibilityStatus::Eligible);
    }

    #[test]
    fn compatibility_rebuild_on_lock_change() {
        let mut target = sample_facts();
        let baseline = sample_facts();
        target
            .lock_files
            .insert("Cargo.lock".into(), "bbb222".into());
        target.dependency_fingerprint = compute_dependency_fingerprint(&target.lock_files);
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
        target.tool_version_source = FactProvenance::Unknown;
        baseline.tool_version = None;
        baseline.tool_version_source = FactProvenance::Unknown;
        let res =
            evaluate_compatibility(&target, &baseline, &["platform".into(), "toolchain".into()]);
        assert_eq!(res.status, CompatibilityStatus::Unknown);
        assert!(res.reasons.iter().any(|r| r.contains("工具链版本")));

        // 有版本字符串但来源为 Unknown 时也不得冒充 Eligible
        target.tool_version = Some("cargo 1.85.0".into());
        baseline.tool_version = Some("cargo 1.85.0".into());
        let res_unverified = evaluate_compatibility(&target, &baseline, &["toolchain".into()]);
        assert_eq!(res_unverified.status, CompatibilityStatus::Unknown);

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
        target.tool_version_source = FactProvenance::Unknown;
        target.os = "linux".into(); // Rebuild
        let res =
            evaluate_compatibility(&target, &baseline, &["toolchain".into(), "platform".into()]);
        assert_eq!(res.status, CompatibilityStatus::Rebuild);
        assert_eq!(res.reasons.len(), 2);

        let blocked = evaluate_compatibility(&target, &baseline, &["nonexistent_rule".into()]);
        assert_eq!(blocked.status, CompatibilityStatus::Blocked);
    }

    #[test]
    fn build_facts_serde_backward_compatibility_and_validation() {
        let facts = sample_facts().with_tool_version("cargo 1.86.0").unwrap();
        assert_eq!(facts.tool_version_source, FactProvenance::Observed);
        let json = serde_json::to_string(&facts).unwrap();
        assert!(json.contains("\"toolVersion\""));
        assert!(json.contains("\"toolVersionSource\":\"observed\""));
        assert!(json.contains("\"commandSource\":\"declared\""));
        assert!(json.contains("\"dependencyFingerprint\""));
        assert!(json.contains("\"cacheSemantics\""));
        let roundtrip: BuildFacts = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, facts);

        // 旧版 JSON（不包含新字段）必须可正常反序列化，且来源字段保守回退为 Unknown
        let legacy_json = r#"{
            "os": "windows",
            "arch": "x86_64",
            "tool": "cargo",
            "lockFiles": { "Cargo.lock": "aaa111" },
            "configDigest": "cfg111",
            "command": ["cargo", "build"],
            "outputs": ["target"]
        }"#;
        let legacy: BuildFacts = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.os, "windows");
        assert_eq!(legacy.tool.as_deref(), Some("cargo"));
        assert_eq!(legacy.command_source, FactProvenance::Unknown);
        assert_eq!(legacy.tool_version_source, FactProvenance::Unknown);
        assert!(legacy.source_commit.is_none());
        assert!(legacy.dependency_fingerprint.is_none());
        assert!(legacy.toolchain_fingerprint.is_none());
        assert!(legacy.workspace_config_digest.is_none());
        assert!(legacy.cache_semantics.is_empty());
        assert!(legacy.key_env_vars.is_empty());

        // 旧版 JSON 缺少 commandSource 时，flags 校验必须保守判为 Unknown
        let res = evaluate_compatibility(&legacy, &legacy, &["flags".into()]);
        assert_eq!(res.status, CompatibilityStatus::Unknown);

        assert!(sample_facts().with_tool_version("bad\nline").is_err());
        assert!(
            sample_facts()
                .with_tool_version("https://token@example.com")
                .is_err()
        );
    }

    #[test]
    fn collect_facts_reads_git_tree_distinguishes_provenance_and_filters_secrets() {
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
        std::fs::write(
            dir.join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.85.0\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join(".cargo")).unwrap();
        std::fs::write(
            dir.join(".cargo/config.toml"),
            "[build]\ntarget = \"x86_64-pc-windows-msvc\"\n",
        )
        .unwrap();
        // 敏感凭据文件即使误提交，也绝不能进入 workspace_config_files
        std::fs::write(
            dir.join(".cargo/credentials.toml"),
            "[registry]\ntoken = \"super-secret\"\n",
        )
        .unwrap();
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

        let fake_env = |key: &str| -> Option<String> {
            match key {
                "CARGO_INCREMENTAL" => Some("1".into()),
                "AWS_SECRET_ACCESS_KEY" => Some("should-never-be-collected".into()),
                "GITHUB_TOKEN" => Some("ghp_should_never_be_collected".into()),
                "RUSTUP_TOOLCHAIN" => Some("https://token@evil.example".into()), // 应被安全校验过滤
                _ => None,
            }
        };

        // 1. 有受信任任务声明时：command_source = Declared，提取所有增强维度
        let facts = collect_facts_with_context(
            &repo,
            cargo,
            spec,
            &["target".into()],
            Some("lightweight"),
            &fake_env,
        )
        .unwrap();

        assert_eq!(facts.os, std::env::consts::OS);
        assert_eq!(facts.arch, std::env::consts::ARCH);
        assert_eq!(facts.source_commit.as_deref(), Some(repo.oid.as_str()));
        assert_eq!(facts.stack.as_deref(), Some("cargo"));
        assert_eq!(facts.tool.as_deref(), Some("cargo"));
        assert_eq!(facts.tool_version.as_deref(), Some("rust:1.85.0"));
        assert_eq!(facts.tool_version_source, FactProvenance::Declared);
        assert!(facts.toolchain_fingerprint.is_some());
        assert!(facts.dependency_fingerprint.is_some());
        assert!(facts.workspace_config_digest.is_some());
        assert!(
            facts
                .workspace_config_files
                .contains_key(".cargo/config.toml")
        );
        assert!(
            !facts
                .workspace_config_files
                .contains_key(".cargo/credentials.toml")
        );
        assert_eq!(
            facts.lock_files.get("Cargo.lock").map(String::as_str),
            Some(digest("version = 3").as_str())
        );
        assert_eq!(
            facts.config_digest.as_deref(),
            Some(digest(cfg_text.trim_end_matches(['\r', '\n'])).as_str())
        );
        assert_eq!(facts.build_configuration.as_deref(), Some("release"));
        assert_eq!(
            facts.build_target.as_deref(),
            Some("x86_64-pc-windows-msvc")
        );
        assert_eq!(facts.cache_profile.as_deref(), Some("lightweight"));
        assert_eq!(
            facts.cache_semantics.get("target"),
            Some(&CacheRootSemantics::BuildArtifacts)
        );
        assert_eq!(
            facts
                .key_env_vars
                .get("CARGO_INCREMENTAL")
                .map(String::as_str),
            Some("1")
        );
        assert!(!facts.key_env_vars.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!facts.key_env_vars.contains_key("GITHUB_TOKEN"));
        assert!(!facts.key_env_vars.contains_key("RUSTUP_TOOLCHAIN"));
        assert!(facts.env_fingerprint.is_some());
        assert_eq!(facts.command, vec!["cargo", "build", "--release"]);
        assert_eq!(facts.command_source, FactProvenance::Declared);
        assert_eq!(facts.outputs, vec!["target"]);

        // 2. 无任务声明（spec = None）时：不得将 suggest() 伪装为 Declared/Observed！
        let no_spec =
            collect_facts_with_context(&repo, cargo, None, &["target".into()], None, &fake_env)
                .unwrap();
        assert_eq!(no_spec.command, vec!["cargo", "build"]);
        assert_eq!(no_spec.command_source, FactProvenance::Suggested);
        assert_eq!(no_spec.build_configuration, None);
        let flags_res = evaluate_compatibility(&no_spec, &no_spec, &["flags".into()]);
        assert_eq!(flags_res.status, CompatibilityStatus::Unknown);
    }

    #[test]
    fn stack_compatibility_policies_are_isolated_and_conservative_by_default() {
        let cargo = stack_compatibility_policy("cargo");
        assert_eq!(
            cargo.default_cross_commit_tier,
            ReuseTier::CrossCommitCompatible
        );
        assert!(cargo.allow_explicit_cross_commit);

        let nsh = stack_compatibility_policy("nsh");
        assert_eq!(
            nsh.default_cross_commit_tier,
            ReuseTier::CrossCommitCompatible
        );
        assert!(nsh.allow_explicit_cross_commit);

        for strict in ["npm", "pnpm", "yarn", "dotnet"] {
            let p = stack_compatibility_policy(strict);
            assert_eq!(p.default_cross_commit_tier, ReuseTier::SameCommitStrict);
            assert!(!p.allow_explicit_cross_commit);
        }

        for unverified in ["maven", "gradle", "python", "cmake", "go", "custom-unknown"] {
            let p = stack_compatibility_policy(unverified);
            assert_eq!(
                p.default_cross_commit_tier,
                ReuseTier::ColdBuild,
                "未验证技术栈 {unverified} 必须默认保守为 ColdBuild"
            );
            assert!(
                !p.allow_explicit_cross_commit,
                "未验证技术栈 {unverified} 不得开放跨提交自动复用"
            );
        }
    }
}
