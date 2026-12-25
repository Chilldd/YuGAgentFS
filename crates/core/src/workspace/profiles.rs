pub(super) mod build_facts;
pub(super) mod pnpm;

pub use build_facts::{
    BuildFacts, CacheRootSemantics, CompatibilityResult, CompatibilityStatus, FactProvenance,
    ReuseTier, StackCompatibilityPolicy, stack_compatibility_policy,
};
pub use pnpm::PnpmRebaseReport;

use super::*;
use std::collections::{BTreeMap, BTreeSet};

const ALLOWED_PROFILES: &[&str] = &[
    "nodejs", "dotnet", "rust", "nsh", "maven", "gradle", "python", "cmake", "go",
];

const ALLOWED_COMPATIBILITY_KEYS: &[&str] = &[
    "toolchain",
    "flags",
    "lock_graph",
    "platform",
    "install_options",
    "workspace_config",
    "env",
    "sdk",
    "tfm",
    "project_graph",
];

const ALLOWED_ACTIVITY_KEYS: &[&str] = &["managed_writer", "cargo_profile_lock"];

#[derive(Debug, Serialize)]
pub struct Project {
    pub id: String,
    pub root: String,
    pub kind: String,
    pub evidence: String,
    pub frameworks: Vec<String>,
}
#[derive(Debug, Serialize)]
pub struct Action {
    pub task: String,
    pub directory: String,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    pub reason: String,
}
#[derive(Debug, Serialize)]
pub struct Transfer {
    pub tasks: Vec<String>,
    pub source: PathBuf,
    pub path: String,
    pub plan: Plan,
    pub actual: Option<Counts>,
    #[serde(rename = "pnpmRestore", skip_serializing_if = "std::ops::Not::not")]
    pub pnpm_restore: bool,
    #[serde(skip)]
    pub(super) signature: String,
    #[serde(skip)]
    pub(super) excludes: Vec<GlobPattern>,
    #[serde(skip)]
    pub(super) activities: Vec<String>,
    #[serde(skip)]
    pub(super) allow_internal_hardlinks: bool,
}
impl Transfer {
    pub(super) fn new(
        tasks: Vec<String>,
        source: PathBuf,
        path: String,
        plan: Plan,
        signature: String,
    ) -> Self {
        Self {
            tasks,
            source,
            path,
            plan,
            actual: None,
            pnpm_restore: false,
            signature,
            excludes: vec![],
            activities: vec![],
            allow_internal_hardlinks: false,
        }
    }
    pub(super) fn with_pnpm_restore(mut self, enable: bool) -> Self {
        self.pnpm_restore = enable;
        self
    }
    pub(super) fn with_excludes(mut self, excludes: Vec<GlobPattern>) -> Self {
        self.excludes = excludes;
        self
    }
    pub(super) fn with_activities(mut self, activities: Vec<String>) -> Self {
        self.activities = activities;
        self
    }
    pub(super) fn with_internal_hardlinks(mut self, enable: bool) -> Self {
        self.allow_internal_hardlinks = enable;
        self
    }
    pub(super) fn signature(&self) -> &str {
        &self.signature
    }
    pub(super) fn excludes(&self) -> &[GlobPattern] {
        &self.excludes
    }
    pub(super) fn activities(&self) -> &[String] {
        &self.activities
    }
    pub(super) fn allow_internal_hardlinks(&self) -> bool {
        self.allow_internal_hardlinks
    }
}

/// 仅对受控 Cargo 构建目录及 NSH `target` 开启树内闭环多硬链接 CoW 拆分。
pub(super) fn allow_cargo_internal_hardlinks(p: &Project, rel_dir: &str) -> bool {
    match p.kind.as_str() {
        "cargo" => true,
        "nsh" => rel_dir == "target",
        _ => false,
    }
}

pub(super) fn effective_activities(p: &Project, spec: Option<&Task>) -> Vec<String> {
    if let Some(t) = spec
        && !t.activity.is_empty()
    {
        return t.activity.clone();
    }
    match p.kind.as_str() {
        "cargo" | "nsh" => vec!["cargo_profile_lock".into()],
        _ => vec![],
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GlobSegment {
    DoubleStar,
    Pattern(String),
}

/// 轻量级路径 Glob 匹配器：使用 `/` 分隔，`*` 匹配单分量内字符，独立 `**` 匹配零或多个分量。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct GlobPattern {
    raw: String,
    segments: Vec<GlobSegment>,
}

fn is_reserved_device_base(base_upper: &str) -> bool {
    matches!(
        base_upper,
        "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        base_upper
            .strip_prefix(prefix)
            .is_some_and(|v| v.chars().count() == 1 && "0123456789¹²³".contains(v))
    })
}

fn validate_glob_segment(seg: &str) -> Result<GlobSegment> {
    if seg.is_empty() || seg == "." || seg == ".." {
        return Err(unsafe_path("排除规则包含空分量或相对穿越分量").at(seg));
    }
    if seg == "**" {
        return Ok(GlobSegment::DoubleStar);
    }
    if seg.contains("**") {
        return Err(invalid("排除规则中的 ** 必须作为独立路径分量使用").at(seg));
    }
    if seg.ends_with([' ', '.'])
        || seg.contains([':', '\\', '?', '"', '<', '>', '|'])
        || seg.chars().any(char::is_control)
    {
        return Err(unsafe_path("排除规则包含不允许的字符、数据流或尾点空格").at(seg));
    }
    if !seg.contains('*') {
        name(seg)?;
    } else if let Some(first_part) = seg.split('.').next()
        && !first_part.contains('*')
        && is_reserved_device_base(&first_part.trim_end().to_ascii_uppercase())
    {
        return Err(unsafe_path("排除规则不能使用系统保留设备名").at(seg));
    }
    Ok(GlobSegment::Pattern(seg.to_lowercase()))
}

fn segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut match_pos = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            match_pos = ti;
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            match_pos += 1;
            ti = match_pos;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

impl GlobPattern {
    pub(super) fn parse(raw: &str) -> Result<Self> {
        if raw.is_empty()
            || raw.starts_with('/')
            || raw.ends_with('/')
            || raw.contains('\\')
            || raw.contains(':')
            || raw.chars().any(char::is_control)
        {
            return Err(
                unsafe_path("排除规则语法无效或包含绝对路径、反斜杠、盘符与数据流").at(raw),
            );
        }
        let mut segments = vec![];
        for seg in raw.split('/') {
            let parsed = validate_glob_segment(seg)?;
            if parsed == GlobSegment::DoubleStar
                && segments.last() == Some(&GlobSegment::DoubleStar)
            {
                continue;
            }
            segments.push(parsed);
        }
        if segments.is_empty() {
            return Err(invalid("排除规则不能为空"));
        }
        Ok(Self {
            raw: raw.to_owned(),
            segments,
        })
    }

    pub(super) fn parse_under_root(root: &str, raw: &str) -> Result<Self> {
        let mut pat = Self::parse(raw)?;
        if root == "." {
            return Ok(pat);
        }
        relative(root)?;
        let mut combined = Vec::with_capacity(pat.segments.len() + 4);
        for part in root.split('/') {
            combined.push(GlobSegment::Pattern(part.to_lowercase()));
        }
        combined.append(&mut pat.segments);
        Ok(Self {
            raw: format!("{root}/{raw}"),
            segments: combined,
        })
    }

    #[allow(dead_code)]
    pub(super) fn raw(&self) -> &str {
        &self.raw
    }

    fn matches_parts(&self, parts: &[String]) -> bool {
        let n = self.segments.len();
        let m = parts.len();
        let mut dp = vec![vec![false; m + 1]; n + 1];
        dp[0][0] = true;
        for i in 1..=n {
            match &self.segments[i - 1] {
                GlobSegment::DoubleStar => {
                    dp[i][0] = dp[i - 1][0];
                    for j in 1..=m {
                        dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
                    }
                }
                GlobSegment::Pattern(pat) => {
                    for j in 1..=m {
                        if dp[i - 1][j - 1] && segment_matches(pat, &parts[j - 1]) {
                            dp[i][j] = true;
                        }
                    }
                }
            }
        }
        dp[n][m]
    }

    #[allow(dead_code)]
    pub(super) fn matches(&self, rel_path: &str) -> bool {
        let parts = normalize_rel_parts(rel_path);
        if parts.is_empty() {
            return false;
        }
        self.matches_parts(&parts)
    }

    /// 命中路径本身或其任一祖先目录时返回 true，确保目录排除语义下推到全部子项。
    pub(super) fn matches_or_ancestor(&self, parts: &[String]) -> bool {
        for len in 1..=parts.len() {
            if self.matches_parts(&parts[..len]) {
                return true;
            }
        }
        false
    }
}

fn normalize_rel_parts(rel_path: &str) -> Vec<String> {
    rel_path
        .replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .map(str::to_lowercase)
        .collect()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u32,
    #[serde(default)]
    workspace: WorkspaceSection,
    #[serde(default)]
    storage: StorageSection,
    #[serde(default)]
    baseline: BaselineSection,
    #[serde(default)]
    exclude: ExcludeSection,
    #[serde(default)]
    task: Vec<Task>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkspaceSection {
    #[serde(default)]
    pub(super) profiles: Vec<String>,
    #[serde(default)]
    pub(super) tasks: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StorageSection {
    #[serde(default)]
    pub(super) mode: Option<Mode>,
    #[serde(default)]
    pub(super) fallback: Vec<Mode>,
    #[serde(default)]
    pub(super) allow_data_copy: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BaselineSection {
    #[serde(default)]
    pub(super) selection: Option<String>,
    #[serde(default)]
    pub(super) version: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExcludeSection {
    #[serde(default)]
    pub(super) paths: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Task {
    pub(super) id: String,
    pub(super) root: String,
    pub(super) command: Vec<String>,
    #[serde(default)]
    pub(super) inherit: Vec<String>,
    #[serde(default)]
    pub(super) required: bool,
    #[serde(default)]
    pub(super) exclude: Vec<String>,
    #[serde(default)]
    pub(super) compatibility: Vec<String>,
    #[serde(default)]
    pub(super) activity: Vec<String>,
}

/// 受信任 `.yug-workspace.toml` 中与存储和基线相关的建议配置（不覆盖显式 CLI 参数）。
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(super) struct ConfigAdvice {
    pub(super) storage_mode: Option<Mode>,
    pub(super) storage_fallback: Vec<Mode>,
    pub(super) allow_data_copy: Option<bool>,
    pub(super) baseline_selection: Option<String>,
    pub(super) baseline_version: Option<String>,
}

/// 完整的 `.yug-workspace.toml` 解析结果。
#[derive(Clone, Debug, Default)]
pub(super) struct ParsedConfig {
    #[allow(dead_code)]
    pub(super) loaded: bool,
    pub(super) profiles: Vec<String>,
    #[allow(dead_code)]
    pub(super) default_tasks: Vec<String>,
    pub(super) storage: StorageSection,
    pub(super) baseline: BaselineSection,
    pub(super) global_excludes: Vec<GlobPattern>,
    pub(super) task_excludes: BTreeMap<String, Vec<GlobPattern>>,
    pub(super) tasks: Vec<Task>,
}

impl ParsedConfig {
    #[allow(dead_code)]
    pub(super) fn advice(&self) -> ConfigAdvice {
        ConfigAdvice {
            storage_mode: self.storage.mode,
            storage_fallback: self.storage.fallback.clone(),
            allow_data_copy: self.storage.allow_data_copy,
            baseline_selection: self.baseline.selection.clone(),
            baseline_version: self.baseline.version.clone(),
        }
    }

    pub(super) fn project_enabled(&self, p: &Project) -> bool {
        self.profiles.is_empty()
            || self
                .profiles
                .iter()
                .any(|prof| profile_matches_kind(prof, &p.kind))
    }

    pub(super) fn excludes_for_task(&self, spec: Option<&Task>) -> Vec<GlobPattern> {
        let mut combined = self.global_excludes.clone();
        if let Some(t) = spec
            && let Some(extra) = self.task_excludes.get(&t.id)
        {
            combined.extend(extra.iter().cloned());
        }
        combined
    }
}

pub(super) fn profile_matches_kind(profile: &str, kind: &str) -> bool {
    match profile {
        "nodejs" => matches!(kind, "npm" | "pnpm" | "yarn" | "node" | "ambiguous"),
        "rust" => kind == "cargo",
        "dotnet" => kind == "dotnet",
        "nsh" => kind == "nsh",
        "maven" => kind == "maven",
        "gradle" => kind == "gradle",
        "python" => kind == "python",
        "cmake" => kind == "cmake",
        "go" => kind == "go",
        _ => false,
    }
}

pub(super) fn discover(repo: &Repo) -> Result<Vec<Project>> {
    let mut projects = vec![];
    for file in &repo.files {
        let (root, base) = file.rsplit_once('/').unwrap_or((".", file));
        if root.split('/').any(|p| {
            matches!(
                p.to_ascii_lowercase().as_str(),
                ".git"
                    | "target"
                    | "node_modules"
                    | "bin"
                    | "obj"
                    | ".nsh"
                    | "build"
                    | ".venv"
                    | ".gradle"
            )
        }) || repo.special.contains(file)
        {
            continue;
        }
        let mut frameworks = vec![];
        let kind = match base {
            "Cargo.toml" => "cargo",
            "nsh.json" => "nsh",
            "pom.xml" => "maven",
            "build.gradle" | "build.gradle.kts" => "gradle",
            "pyproject.toml" => "python",
            "CMakeLists.txt" => "cmake",
            "go.mod" => "go",
            "package.json" => {
                let data = repo.blob(file)?;
                let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&data) else {
                    projects.push(Project {
                        id: format!("{root}:unknown"),
                        root: root.into(),
                        kind: "unknown".into(),
                        evidence: file.clone(),
                        frameworks,
                    });
                    continue;
                };
                for k in ["vite", "react", "vue"] {
                    if ["devDependencies", "dependencies"]
                        .iter()
                        .any(|group| pkg[*group].get(k).is_some())
                    {
                        frameworks.push(k.to_string())
                    }
                }
                let mut managers = BTreeSet::new();
                if let Some(pm) = pkg["packageManager"].as_str() {
                    managers.insert(pm.split('@').next().unwrap_or(""));
                }
                for (lock, pm) in [
                    ("package-lock.json", "npm"),
                    ("pnpm-lock.yaml", "pnpm"),
                    ("yarn.lock", "yarn"),
                ] {
                    if repo.files.contains(&join(root, lock)) {
                        managers.insert(pm);
                    }
                }
                match managers.len() {
                    0 => "node",
                    1 => match managers.first().copied() {
                        Some("npm") => "npm",
                        Some("pnpm") => "pnpm",
                        Some("yarn") => "yarn",
                        _ => "node",
                    },
                    _ => "ambiguous",
                }
            }
            _ if base.ends_with(".csproj") || base.ends_with(".sln") || base.ends_with(".slnx") => {
                "dotnet"
            }
            _ => continue,
        };
        let id = if kind == "dotnet" {
            file.clone()
        } else if root == "." {
            kind.into()
        } else {
            root.into()
        };
        projects.push(Project {
            id,
            root: root.into(),
            kind: kind.into(),
            evidence: file.clone(),
            frameworks,
        })
    }
    for i in 0..projects.len() {
        let root = &projects[i].root;
        if projects[i].kind != "dotnet"
            && projects
                .iter()
                .filter(|p| p.root == *root && p.kind != "dotnet")
                .count()
                > 1
        {
            projects[i].id = format!("{}:{}", root, projects[i].kind)
        }
    }
    Ok(projects)
}

pub(super) fn join(root: &str, path: &str) -> String {
    if root == "." {
        path.into()
    } else {
        format!("{root}/{path}")
    }
}

pub(super) fn regular(repo: &Repo, root: &str, name: &str) -> bool {
    let file = join(root, name);
    repo.files.contains(&file) && !repo.special.contains(&file)
}

fn safe_relative_dir(dir: &str) -> bool {
    !dir.is_empty() && dir != "." && relative(dir).is_ok()
}

fn extract_cargo_target_dir(command: &[String]) -> Option<&str> {
    let args: Vec<&str> = command.iter().map(String::as_str).collect();
    let dir = match args.as_slice() {
        ["cargo", "build", "--target-dir", dir]
        | ["cargo", "build", "--release", "--target-dir", dir]
        | ["cargo", "build", "--target-dir", dir, "--release"] => *dir,
        _ => return None,
    };
    safe_relative_dir(dir).then_some(dir)
}

fn safe_go_package_pattern(pkg: &str) -> bool {
    if pkg == "./..." || pkg == "." {
        return true;
    }
    if pkg.is_empty()
        || pkg.starts_with('-')
        || pkg.contains('\\')
        || pkg.contains(':')
        || pkg.chars().any(char::is_control)
    {
        return false;
    }
    let trimmed = pkg.strip_prefix("./").unwrap_or(pkg);
    let trimmed = trimmed.strip_suffix("/...").unwrap_or(trimmed);
    !trimmed.is_empty() && relative(trimmed).is_ok()
}

pub(super) fn matches_task(p: &Project, command: &[String]) -> bool {
    let args = command.iter().map(String::as_str).collect::<Vec<_>>();
    match (p.kind.as_str(), args.as_slice()) {
        ("cargo", ["cargo", "build"] | ["cargo", "build", "--release"]) => true,
        ("cargo", _) => extract_cargo_target_dir(command).is_some(),
        ("nsh", ["node", "scripts/nsh.mjs", "build"])
        | ("npm", ["npm", "ci"] | ["npm", "run", "build"])
        | ("pnpm", ["pnpm", "install"] | ["pnpm", "run", "build"])
        | ("yarn", ["yarn", "install"] | ["yarn", "build"])
        | ("dotnet", ["dotnet", "build" | "restore"])
        | ("maven", ["mvn", "compile" | "package"])
        | ("gradle", ["gradle", "build"]) => true,
        ("dotnet", ["dotnet", "build" | "restore", file]) => {
            p.evidence.rsplit('/').next() == Some(*file)
        }
        ("cmake", ["cmake", "-B" | "--build", dir]) => safe_relative_dir(dir),
        ("cmake", ["cmake", "--build", dir, "--config", cfg]) => {
            safe_relative_dir(dir) && !cfg.is_empty() && !cfg.starts_with('-') && name(cfg).is_ok()
        }
        ("go", ["go", "build"]) => true,
        ("go", ["go", "build", target]) => safe_go_package_pattern(target),
        _ => false,
    }
}

pub(super) fn suggest(p: &Project, repo: &Repo) -> Vec<String> {
    match p.kind.as_str() {
        "npm" if regular(repo, &p.root, "package-lock.json") => vec!["npm", "ci"],
        "pnpm" => vec!["pnpm", "install"],
        "yarn" => vec!["yarn", "install"],
        "cargo" => vec!["cargo", "build"],
        "nsh" if regular(repo, &p.root, "scripts/nsh.mjs") => {
            vec!["node", "scripts/nsh.mjs", "build"]
        }
        "dotnet" => vec![
            "dotnet",
            "restore",
            p.evidence.rsplit('/').next().unwrap_or_default(),
        ],
        "maven" => vec!["mvn", "compile"],
        "gradle" => vec!["gradle", "build"],
        "cmake" => vec!["cmake", "-B", "build"],
        "go" => vec!["go", "build", "./..."],
        "python" => vec![],
        _ => vec![],
    }
    .into_iter()
    .map(String::from)
    .collect()
}

/// 最高优先级敏感路径硬拒绝检查，不能被任何项目配置移除或覆盖。
pub(super) fn check_sensitive(p: &Path) -> Result<()> {
    for part in p.iter() {
        let n = part.to_string_lossy().to_lowercase();
        if n == ".git"
            || n.starts_with(".env")
            || matches!(
                n.as_str(),
                ".npmrc"
                    | ".netrc"
                    | ".git-credentials"
                    | "credentials"
                    | "credentials.toml"
                    | "id_rsa"
                    | "id_ed25519"
                    | ".ssh"
                    | ".aws"
            )
            || [".pem", ".key", ".pfx", ".p12"]
                .iter()
                .any(|ext| n.ends_with(ext))
        {
            return Err(unsafe_path("缓存中存在敏感文件").at(p));
        }
    }
    Ok(())
}

/// 检查相对仓库根的路径是否允许进入缓存传输：
/// 1. 内置敏感路径永远最高优先级硬拒绝；
/// 2. 内置临时文件/目录排除与配置 Glob 排除取并集。
pub(super) fn check_entry_with_excludes(
    rel_to_repo: &Path,
    excludes: &[GlobPattern],
) -> Result<bool> {
    check_sensitive(rel_to_repo)?;
    for part in rel_to_repo.iter() {
        let n = part.to_string_lossy().to_lowercase();
        if matches!(n.as_str(), ".cargo-lock" | ".vite" | ".cache") {
            return Ok(false);
        }
    }
    if !excludes.is_empty() {
        let raw = rel_to_repo.to_string_lossy();
        let parts = normalize_rel_parts(&raw);
        if !parts.is_empty() && excludes.iter().any(|g| g.matches_or_ancestor(&parts)) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
pub(super) fn check_entry(p: &Path) -> Result<bool> {
    check_entry_with_excludes(p, &[])
}

/// 构造供 `Request::filtered(...)` 使用的条目过滤器，把传输根内的相对路径拼接为相对仓库根路径后校验。
pub(super) fn make_entry_filter(
    transfer_root: String,
    excludes: Vec<GlobPattern>,
) -> impl FnMut(&Path) -> Result<bool> {
    move |rel: &Path| {
        let repo_rel = if transfer_root == "." || transfer_root.is_empty() {
            rel.to_path_buf()
        } else {
            Path::new(&transfer_root).join(rel)
        };
        check_entry_with_excludes(&repo_rel, &excludes)
    }
}

pub(super) fn parse_full_config(
    repo: &Repo,
    trust_config: bool,
    tasks: &mut Vec<String>,
    warnings: &mut Vec<String>,
) -> Result<ParsedConfig> {
    let file = ".yug-workspace.toml";
    if !repo.files.iter().any(|p| p == file) {
        return Ok(ParsedConfig::default());
    }
    if !trust_config {
        warnings.push("未授权目标提交的项目配置，已忽略".into());
        return Ok(ParsedConfig::default());
    }
    if repo.special.iter().any(|p| p == file) {
        return Err(unsafe_path("配置不能是链接"));
    }
    let cfg: Config = toml::from_str(&repo.blob(file)?)
        .map_err(|_| invalid("项目 TOML 无效或包含未支持的字段"))?;
    if cfg.version != 1 {
        return Err(invalid("配置版本必须为 1"));
    }

    let mut normalized_profiles = Vec::with_capacity(cfg.workspace.profiles.len());
    for p in &cfg.workspace.profiles {
        let lower = p.to_ascii_lowercase();
        if !ALLOWED_PROFILES.contains(&lower.as_str()) {
            return Err(invalid("配置 workspace.profiles 包含未支持的技术栈名称").at(p));
        }
        if !normalized_profiles.contains(&lower) {
            normalized_profiles.push(lower);
        }
    }

    if let Some(sel) = cfg.baseline.selection.as_deref()
        && !matches!(sel, "explicit" | "auto")
    {
        return Err(invalid("配置 baseline.selection 仅支持 explicit 或 auto").at(sel));
    }
    if let Some(ver) = cfg.baseline.version.as_deref() {
        name(ver).map_err(|_| invalid("配置 baseline.version 包含无效标识字符").at(ver))?;
    }

    let mut global_excludes = Vec::with_capacity(cfg.exclude.paths.len());
    for raw in &cfg.exclude.paths {
        global_excludes.push(GlobPattern::parse(raw)?);
    }

    let mut keys = BTreeSet::new();
    let mut task_excludes = BTreeMap::new();
    for t in &cfg.task {
        if t.root != "." {
            relative(&t.root)?;
        }
        if t.id.is_empty() || !keys.insert(&t.id) || t.command.is_empty() {
            return Err(invalid("任务 ID 重复或任务参数不完整"));
        }
        for p in &t.inherit {
            relative(p)?;
        }
        let mut parsed_task_excludes = Vec::with_capacity(t.exclude.len());
        for raw in &t.exclude {
            parsed_task_excludes.push(GlobPattern::parse_under_root(&t.root, raw)?);
        }
        if !parsed_task_excludes.is_empty() {
            task_excludes.insert(t.id.clone(), parsed_task_excludes);
        }
        for key in &t.compatibility {
            if !ALLOWED_COMPATIBILITY_KEYS.contains(&key.as_str()) {
                return Err(invalid("任务 compatibility 包含未支持的维度键").at(key));
            }
        }
        for key in &t.activity {
            if !ALLOWED_ACTIVITY_KEYS.contains(&key.as_str()) {
                return Err(invalid("任务 activity 包含未支持的活动检查键").at(key));
            }
        }
    }

    if tasks.is_empty() {
        *tasks = cfg.workspace.tasks.clone();
    }

    Ok(ParsedConfig {
        loaded: true,
        profiles: normalized_profiles,
        default_tasks: cfg.workspace.tasks,
        storage: cfg.storage,
        baseline: cfg.baseline,
        global_excludes,
        task_excludes,
        tasks: cfg.task,
    })
}

pub(super) fn resolve_selections<'a>(
    projects: &'a [Project],
    cfg: &'a [Task],
    tasks: &[String],
) -> Result<Vec<(String, &'a Project, Option<&'a Task>)>> {
    let mut selections = vec![];
    for task in tasks {
        let spec = cfg.iter().find(|t| t.id == *task);
        let mut matches = projects.iter().filter(|p| match spec {
            Some(t) => p.root == t.root && matches_task(p, &t.command),
            None => p.id == *task,
        });
        let p = matches
            .next()
            .ok_or_else(|| invalid("未找到匹配任务，先预览项目 ID 或检查配置").at(task))?;
        if matches.next().is_some() {
            return Err(invalid("任务对应多个项目，请明确指定"));
        }
        selections.push((task.clone(), p, spec));
    }
    Ok(selections)
}

pub(super) fn task_inherit_paths(p: &Project, spec: Option<&Task>) -> Vec<String> {
    spec.map(|t| t.inherit.clone())
        .unwrap_or_else(|| match p.kind.as_str() {
            "cargo" | "nsh" => vec!["target".into()],
            "npm" => vec!["node_modules".into()],
            _ => vec![],
        })
}

fn nsh_output(path: &str) -> bool {
    matches!(path, "target" | ".nsh/rust-describe" | ".nsh/out")
}

fn pnpm_candidate_path(p: &Project, path: &str, repo: &Repo) -> bool {
    let has_lock = regular(repo, &p.root, "pnpm-lock.yaml")
        || (p.root != "."
            && regular(repo, ".", "pnpm-lock.yaml")
            && regular(repo, ".", "pnpm-workspace.yaml"));
    if !has_lock {
        return false;
    }
    if path == "node_modules" {
        return true;
    }
    if let Some(sub) = path.strip_suffix("/node_modules") {
        if !safe_relative_dir(sub)
            || sub
                .split('/')
                .any(|seg| seg.eq_ignore_ascii_case("node_modules"))
        {
            return false;
        }
        let sub_root = join(&p.root, sub);
        return regular(repo, &sub_root, "package.json");
    }
    false
}

pub(super) fn candidate_for_task(
    p: &Project,
    path: &str,
    repo: &Repo,
    spec: Option<&Task>,
) -> bool {
    let tracked = |n: &str| regular(repo, &p.root, n);
    match p.kind.as_str() {
        "cargo" => {
            if !tracked("Cargo.lock") {
                return false;
            }
            if let Some(t) = spec
                && let Some(custom_dir) = extract_cargo_target_dir(&t.command)
            {
                return path == custom_dir && t.inherit.iter().any(|x| x == custom_dir);
            }
            path == "target"
        }
        "nsh" => tracked("scripts/nsh.mjs") && nsh_output(path),
        "npm" => path == "node_modules" && tracked("package-lock.json"),
        "pnpm" => {
            // MVP 默认不继承 pnpm node_modules；仅当受信任配置显式声明 inherit 且存在受控普通 pnpm-lock.yaml 时放行。
            spec.is_some_and(|t| t.inherit.iter().any(|x| x == path))
                && pnpm_candidate_path(p, path, repo)
        }
        _ => false,
    }
}

#[cfg(test)]
pub(super) fn candidate(p: &Project, path: &str, repo: &Repo) -> bool {
    candidate_for_task(p, path, repo, None)
}

pub(super) fn conflict(path: &str, files: &[String]) -> Result<()> {
    if files
        .iter()
        .any(|f| overlaps(Path::new(path), Path::new(f)))
    {
        return Err(
            Error::new("PATH_CONFLICT", "plan", "缓存与受控路径或其他发布单元重叠").at(path),
        );
    }
    Ok(())
}

#[derive(Debug)]
pub(super) enum CacheSource {
    Worktree(PathBuf),
    Baseline(baseline::ResolvedBaseline),
}

pub(super) fn plan(
    engine: &Engine,
    repo: &Repo,
    o: &Options,
    ws: &mut Workspace,
) -> Result<Option<CacheSource>> {
    o.cancel.check()?;
    if o.source.is_some() && o.baseline.is_some() {
        return Err(invalid("不能同时指定 --source 和 --baseline"));
    }
    if o.baseline.is_some() && o.mode == Mode::Standard {
        return Err(invalid(
            "使用 --baseline 须指定 --mode lightweight、cached-copy 或 auto",
        ));
    }
    ws.projects = discover(repo)?;
    ws.tasks = o.tasks.clone();
    let parsed = parse_full_config(repo, o.trust_config, &mut ws.tasks, &mut ws.warnings)?;
    if !parsed.profiles.is_empty() {
        ws.projects.retain(|p| {
            parsed
                .profiles
                .iter()
                .any(|prof| profile_matches_kind(prof, &p.kind))
        });
    }
    let cfg = &parsed.tasks;
    ws.tasks.sort();
    ws.tasks.dedup();

    // 配置只能收紧而不能放宽操作者禁用复制的约束；CLI 显式参数始终优先于配置建议。
    let effective_allow_copy = o.allow_copy && parsed.storage.allow_data_copy.unwrap_or(true);
    let config_explicit_baseline = parsed.baseline.selection.as_deref() == Some("explicit");
    let effective_baseline = o.baseline.as_deref().or(if config_explicit_baseline {
        parsed.baseline.version.as_deref()
    } else {
        None
    });

    let source = if o.mode != Mode::Standard {
        if let Some(src_arg) = o.source.as_deref() {
            if ws.tasks.is_empty() || !o.source_stable {
                return Err(invalid(
                    "继承须选择任务并确认来源已停写且工具链、参数与产物兼容",
                ));
            }
            let p = local(src_arg)?;
            same(&p, &ws.management.volume)?;
            repo.check_source(&p)?;
            Some(CacheSource::Worktree(p))
        } else {
            let (expected_paths, required_paths) = if ws.tasks.is_empty() {
                let mut paths = vec![];
                for p in &ws.projects {
                    for dir in task_inherit_paths(p, None) {
                        if candidate_for_task(p, &dir, repo, None) {
                            paths.push(join(&p.root, &dir));
                        }
                    }
                }
                (paths, vec![])
            } else {
                let pre_selections = resolve_selections(&ws.projects, cfg, &ws.tasks)?;
                let mut exp = vec![];
                let mut req = vec![];
                for (_, p, spec) in pre_selections {
                    let needed = spec.is_some_and(|t| t.required);
                    for dir in task_inherit_paths(p, spec) {
                        if candidate_for_task(p, &dir, repo, spec) {
                            let full = join(&p.root, &dir);
                            if needed {
                                req.push(full.clone());
                            }
                            exp.push(full);
                        }
                    }
                }
                (exp, req)
            };

            let resolved = if config_explicit_baseline && effective_baseline.is_none() {
                None
            } else {
                baseline::resolve_for_workspace(
                    &ws.management,
                    &repo.key,
                    &repo.oid,
                    effective_baseline,
                    &expected_paths,
                    &required_paths,
                    &o.cancel,
                )?
            };
            if let Some(bl) = resolved {
                if ws.tasks.is_empty() {
                    // 优先尝试按 Baseline 原任务名解析；若包含未授权的 .yug-workspace.toml 任务，
                    // 则按缓存条目路径反推当前可识别的标准项目 ID，避免 Auto 模式报错。
                    if resolve_selections(&ws.projects, cfg, &bl.tasks).is_ok() {
                        ws.tasks = bl.tasks.clone();
                    } else {
                        let matched_projects: Vec<String> =
                            ws.projects
                                .iter()
                                .filter(|p| {
                                    task_inherit_paths(p, None).iter().any(|dir| {
                                        candidate_for_task(p, dir, repo, None)
                                            && bl.entries.keys().any(|k| {
                                                k.eq_ignore_ascii_case(&join(&p.root, dir))
                                            })
                                    })
                                })
                                .map(|p| p.id.clone())
                                .collect();
                        if matched_projects.is_empty() {
                            return Err(invalid(
                                "指定 Baseline 包含项目配置任务，请传入 --trust-config 或显式指定 --task",
                            ));
                        }
                        ws.tasks = matched_projects;
                    }
                    ws.tasks.sort();
                    ws.tasks.dedup();
                }
                ws.warnings.extend(bl.warnings.iter().cloned());
                ws.baseline_id = Some(bl.baseline_id.clone());
                Some(CacheSource::Baseline(bl))
            } else {
                let any_required = !required_paths.is_empty()
                    || ws.tasks.iter().any(|t| {
                        cfg.iter()
                            .find(|spec| spec.id == *t)
                            .is_some_and(|spec| spec.required)
                    });
                if o.mode == Mode::Auto && !any_required {
                    if config_explicit_baseline && effective_baseline.is_none() {
                        ws.warnings.push(
                            "项目配置要求显式选择 Baseline 但未指定版本，已回退 Standard".into(),
                        );
                    } else {
                        ws.warnings
                            .push("未找到当前提交对应的受管 Baseline，已回退 Standard".into());
                    }
                    None
                } else if config_explicit_baseline && effective_baseline.is_none() {
                    return Err(Error::new(
                        "BASELINE_NOT_FOUND",
                        "plan",
                        "项目配置要求显式选择 Baseline，请通过 --baseline 或 baseline.version 指定版本",
                    ));
                } else {
                    return Err(Error::new(
                        "BASELINE_NOT_FOUND",
                        "plan",
                        "未找到当前提交对应的可用 Baseline，请先执行 baseline create 或指定 --source --source-stable",
                    ));
                }
            }
        }
    } else {
        None
    };

    let mut required = false;
    let mut actions = vec![];
    let selections = if ws.tasks.is_empty() {
        ws.projects
            .iter()
            .map(|p| (p.id.clone(), p, None))
            .collect()
    } else {
        resolve_selections(&ws.projects, cfg, &ws.tasks)?
    };
    for (task, p, spec) in selections {
        o.cancel.check()?;
        if p.kind == "ambiguous" {
            if source.is_some() {
                return Err(
                    Error::new("AMBIGUOUS_MANAGER", "plan", "包管理器声明与锁文件冲突").at(&p.root),
                );
            }
            ws.warnings
                .push(format!("{} 的包管理器不明确，请先确认锁文件", p.root));
        }
        let mut reason = "未继承，按项目准备依赖或构建";
        let mut npm_cache = false;
        let mut pnpm_cache = false;
        let excludes = parsed.excludes_for_task(spec);
        let activities = effective_activities(p, spec);
        if let Some(src_kind) = &source {
            let needed = spec.is_some_and(|t| t.required);
            required |= needed;
            let paths = task_inherit_paths(p, spec);
            if paths.is_empty() && needed {
                return Err(invalid("必要任务缺少可继承项"));
            }
            let full_outputs: Vec<String> = paths.iter().map(|d| join(&p.root, d)).collect();
            if let CacheSource::Worktree(src) = src_kind
                && !activities.is_empty()
            {
                super::lifecycle::check_activity_locks(src, &full_outputs, &activities, &o.cancel)?;
            }
            if let CacheSource::Baseline(bl) = src_kind {
                // 优先按当前任务名查找 BuildFacts；若任务改名/别名，则通过匹配缓存条目的原捕获任务或输出路径反查，
                // 避免换个任务名继承同一路径时静默绕过兼容性检查。
                let mut matched_facts: Vec<&BuildFacts> = vec![];
                if let Some(f) = bl.build_facts.get(&task) {
                    matched_facts.push(f);
                } else {
                    for out in &full_outputs {
                        if let Some(entry) = bl.entries.get(out) {
                            for orig_task in &entry.tasks {
                                if let Some(f) = bl.build_facts.get(orig_task)
                                    && !matched_facts.contains(&f)
                                {
                                    matched_facts.push(f);
                                }
                            }
                        }
                    }
                    if matched_facts.is_empty() {
                        for f in bl.build_facts.values() {
                            if full_outputs
                                .iter()
                                .any(|out| f.outputs.iter().any(|o| o.eq_ignore_ascii_case(out)))
                            {
                                matched_facts.push(f);
                            }
                        }
                    }
                }
                let has_any_entry = full_outputs.iter().any(|out| bl.entries.contains_key(out));
                if matched_facts.is_empty() && has_any_entry {
                    ws.warnings.push(format!(
                        "任务 {task} 未在 Baseline 中找到对应的构建事实（Unknown），请自行核实环境与参数兼容性"
                    ));
                } else if !matched_facts.is_empty() {
                    let target_facts = build_facts::collect_facts(repo, p, spec, &full_outputs)?;
                    let rules: Vec<String> = match spec {
                        Some(t) if !t.compatibility.is_empty() => t.compatibility.clone(),
                        _ => vec![
                            "platform".into(),
                            "lock_graph".into(),
                            "workspace_config".into(),
                        ],
                    };
                    let mut incompatible_reasons: Vec<String> = vec![];
                    for bl_facts in matched_facts {
                        let compat =
                            build_facts::evaluate_compatibility(&target_facts, bl_facts, &rules);
                        match compat.status {
                            CompatibilityStatus::Eligible => {}
                            CompatibilityStatus::Unknown => {
                                for r in &compat.reasons {
                                    ws.warnings
                                        .push(format!("任务 {task} Baseline 兼容性待核实：{r}"));
                                }
                            }
                            CompatibilityStatus::Rebuild | CompatibilityStatus::Blocked => {
                                incompatible_reasons.extend(compat.reasons);
                            }
                        }
                    }
                    if !incompatible_reasons.is_empty() {
                        let detail = incompatible_reasons.join("；");
                        if needed {
                            return Err(Error::new(
                                "INCOMPATIBLE_CACHE",
                                "plan",
                                format!("受管 Baseline 与当前任务不兼容：{detail}"),
                            )
                            .at(&task));
                        }
                        ws.warnings
                            .push(format!("任务 {task} Baseline 不兼容已跳过继承：{detail}"));
                        reason = "Baseline 与当前环境或锁文件不兼容，须重新准备";
                        let mut command = suggest(p, repo);
                        if matches!(
                            p.kind.as_str(),
                            "cargo" | "maven" | "gradle" | "cmake" | "go"
                        ) && let Some(spec) = spec
                        {
                            command = spec.command.clone();
                        }
                        actions.push((
                            false,
                            false,
                            Action {
                                task,
                                directory: p.root.clone(),
                                kind: if command.is_empty() {
                                    "manual"
                                } else {
                                    "command"
                                },
                                command,
                                reason: reason.into(),
                            },
                        ));
                        continue;
                    }
                }
            }
            for dir in paths {
                let path = join(&p.root, &dir);
                if !check_entry_with_excludes(Path::new(&path), &excludes)?
                    || !candidate_for_task(p, &dir, repo, spec)
                {
                    if needed || spec.is_some() {
                        return Err(Error::new(
                            "INCOMPATIBLE_CACHE",
                            "plan",
                            "未支持的产物、路径被排除或缺少受控锁文件",
                        )
                        .at(path));
                    }
                    reason = "兼容性未知，须重新准备";
                    continue;
                }
                let allow_hl = matches!(src_kind, CacheSource::Worktree(_))
                    && allow_cargo_internal_hardlinks(p, &dir);
                conflict(&path, &repo.files)?;
                if let Some(existing) = ws.transfers.iter_mut().find(|t| t.path == path) {
                    if existing.excludes != excludes {
                        return Err(Error::new(
                            "PATH_CONFLICT",
                            "plan",
                            "同一缓存路径被多个任务指定了不同的排除规则",
                        )
                        .at(path));
                    }
                    if existing.allow_internal_hardlinks != allow_hl {
                        return Err(Error::new(
                            "PATH_CONFLICT",
                            "plan",
                            "同一缓存路径被多个任务指定了冲突的硬链接策略",
                        )
                        .at(path));
                    }
                    existing.tasks.push(task.clone());
                    existing.pnpm_restore |= p.kind == "pnpm";
                    for a in &activities {
                        if !existing.activities.contains(a) {
                            existing.activities.push(a.clone());
                        }
                    }
                    npm_cache = p.kind == "npm";
                    pnpm_cache = p.kind == "pnpm";
                    continue;
                }
                conflict(
                    &path,
                    &ws.transfers
                        .iter()
                        .map(|t| t.path.clone())
                        .collect::<Vec<_>>(),
                )?;
                let (from, preview_dir, expected_sig) = match src_kind {
                    CacheSource::Worktree(src) => {
                        let from = src.join(&path);
                        match Chain::open(&from) {
                            Err(e) if !needed && is_not_found(&e) => {
                                reason = "来源缺少可选缓存";
                                continue;
                            }
                            Err(e) => return Err(e),
                            Ok(pin) => {
                                if capabilities(pin.last())?.volume != ws.management.volume {
                                    return Err(Error::new(
                                        "VOLUME_MISMATCH",
                                        "plan",
                                        "缓存不在项目所在卷",
                                    )
                                    .at(from));
                                }
                                if !pin.last().metadata()?.is_dir() {
                                    return Err(unsafe_path("缓存必须为目录").at(from));
                                }
                            }
                        }
                        (from, src.as_path(), None)
                    }
                    CacheSource::Baseline(bl) => {
                        let Some(entry) = bl.entries.get(&path) else {
                            if needed {
                                return Err(Error::new(
                                    "INCOMPATIBLE_CACHE",
                                    "plan",
                                    "受管 Baseline 缺少必要缓存条目",
                                )
                                .at(&path));
                            }
                            reason = "Baseline 缺少可选缓存";
                            continue;
                        };
                        let root_pin = same(&bl.root, &ws.management.volume)?;
                        if id(root_pin.last())? != bl.root_id {
                            return Err(unsafe_path("受管 Baseline 身份已改变").at(&bl.root));
                        }
                        let from = bl.root.join(&path);
                        let pin = same(&from, &ws.management.volume)?;
                        if !pin.ids.contains(&bl.root_id)
                            || !pin.last().metadata()?.is_dir()
                            || id(pin.last())? != entry.id
                        {
                            return Err(unsafe_path("受管 Baseline 缓存条目身份已改变").at(&from));
                        }
                        (from, bl.root.as_path(), Some(entry.signature.as_str()))
                    }
                };
                let mode = if o.mode == Mode::CachedCopy {
                    CloneMode::Copy
                } else {
                    CloneMode::Auto
                };
                // 预览时目标树还不存在，用来源同卷的未占用兄弟名估算，实际路径另做冲突检查。
                let preview = preview_dir.join(format!(".yug-preview-{}", ws.workspace_id));
                let filter = make_entry_filter(path.clone(), excludes.clone());
                let mut req = o.request(engine, &from, &preview).mode(mode);
                if p.kind == "pnpm" {
                    req = req.internal_junctions(preview_dir.to_path_buf(), ws.path.clone());
                }
                if allow_hl {
                    req = req.allow_internal_hardlinks();
                }
                let (plan, signature, _) = req.filtered(filter, None)?;
                if let Some(expected) = expected_sig
                    && expected != signature
                {
                    return Err(Error::new(
                        "BASELINE_TAMPERED",
                        "verify",
                        "受管 Baseline 缓存元数据或内容已被外部篡改，请重新创建 Baseline",
                    )
                    .at(&from));
                }
                if plan.planned.logical_bytes == 0 {
                    if needed {
                        return Err(
                            Error::new("INCOMPATIBLE_CACHE", "plan", "必要缓存为空").at(path)
                        );
                    }
                    reason = "缓存为空，须重新准备";
                    continue;
                }
                npm_cache = p.kind == "npm";
                pnpm_cache = p.kind == "pnpm";
                reason = "缓存已纳入计划，仍由工具判定是否重建";
                ws.transfers.push(Transfer {
                    tasks: vec![task.clone()],
                    source: from,
                    path,
                    plan,
                    pnpm_restore: pnpm_cache,
                    signature,
                    actual: None,
                    excludes: excludes.clone(),
                    activities: activities.clone(),
                    allow_internal_hardlinks: allow_hl,
                });
            }
        }
        let mut command = suggest(p, repo);
        if matches!(
            p.kind.as_str(),
            "cargo" | "maven" | "gradle" | "cmake" | "go"
        ) && let Some(spec) = spec
        {
            command = spec.command.clone();
        }
        if command.is_empty() {
            reason = match p.kind.as_str() {
                "npm" => "缺少受控的普通 package-lock.json，请确认安装方式",
                "nsh" => "缺少受控的 scripts/nsh.mjs，请确认构建入口",
                "python" => "Python 虚拟环境依赖解释器与路径绑定，请使用项目原生工具重新准备",
                _ => "请确认项目声明、包管理器及锁文件后再准备依赖",
            };
        }
        actions.push((
            npm_cache,
            pnpm_cache,
            Action {
                task,
                directory: p.root.clone(),
                kind: if command.is_empty() {
                    "manual"
                } else {
                    "command"
                },
                command,
                reason: reason.into(),
            },
        ));
    }
    let shared = ws.transfers.iter().any(|t| t.plan.planned.cloned_bytes > 0);
    ws.actual_mode = match o.mode {
        Mode::Standard => Mode::Standard,
        Mode::CachedCopy if !ws.transfers.is_empty() => Mode::CachedCopy,
        _ if shared => Mode::Lightweight,
        Mode::Auto if effective_allow_copy && !ws.transfers.is_empty() => {
            ws.warnings
                .push("无可共享整簇，按显式授权改用 CachedCopy".into());
            Mode::CachedCopy
        }
        Mode::Auto if !required => {
            if source.is_some() {
                ws.warnings.push("无可共享的范围，回退 Standard".into());
            }
            ws.transfers.clear();
            ws.baseline_id = None;
            Mode::Standard
        }
        _ => {
            return Err(Error::new(
                "CLONE_UNSUPPORTED",
                "plan",
                "选定任务无可用缓存或无可共享整簇",
            ));
        }
    };
    for (npm_cache, pnpm_cache, mut action) in actions {
        if npm_cache && ws.actual_mode != Mode::Standard {
            action.kind = "manual";
            action.command.clear();
            action.reason = "安装树继承不能证明依赖完整，请验证依赖，缺失时执行 npm ci".into();
        } else if pnpm_cache && ws.actual_mode != Mode::Standard {
            action.kind = "manual";
            action.command.clear();
            action.reason =
                "pnpm 依赖树恢复不能证明依赖完整，请验证依赖，缺失时执行 pnpm install".into();
        } else if ws.actual_mode == Mode::Standard
            && o.mode == Mode::Auto
            && action.kind == "command"
        {
            action.reason = "已回退 Standard，请重新准备".into();
        }
        ws.next_actions.push(action);
    }
    ws.preparation_required = !ws.next_actions.is_empty() || !repo.special.is_empty();
    Ok(source)
}

pub(super) fn execute(
    engine: &Engine,
    repo: &Repo,
    o: &Options,
    ws: &mut Workspace,
    source: Option<&CacheSource>,
) -> Result<()> {
    if ws.transfers.is_empty() {
        return Ok(());
    }
    let src = source.ok_or_else(|| invalid("缺少缓存来源"))?;
    let src_root: &Path = match src {
        CacheSource::Worktree(p) => {
            repo.check_source(p)?;
            for t in &ws.transfers {
                if !t.activities.is_empty() {
                    super::lifecycle::check_activity_locks(
                        p,
                        std::slice::from_ref(&t.path),
                        &t.activities,
                        &o.cancel,
                    )?;
                }
            }
            p.as_path()
        }
        CacheSource::Baseline(bl) => {
            let root_pin = same(&bl.root, &ws.management.volume)?;
            if id(root_pin.last())? != bl.root_id {
                return Err(unsafe_path("受管 Baseline 身份已改变").at(&bl.root));
            }
            bl.root.as_path()
        }
    };
    for t in &ws.transfers {
        o.cancel.check()?;
        let dst = ws.path.join(&t.path);
        let root = Chain::open(&ws.path)?;
        let mut cursor = ws.path.clone();
        if let Some(rel_parent) = Path::new(&t.path).parent() {
            for component in rel_parent.iter() {
                cursor.push(component);
                mkdir(&cursor, false)?;
            }
        }
        let pin = same(parent(&dst)?, &ws.management.volume)?;
        if !pin.ids.contains(&id(root.last())?) {
            return Err(unsafe_path("目标逃逸"));
        }
        absent(pin.last(), leaf(&dst)?)?;
    }
    let mut verify_targets: Vec<String> = vec![];
    for t in &mut ws.transfers {
        o.cancel.check()?;
        let dst = ws.path.join(&t.path);
        let req_mode = if ws.actual_mode == Mode::CachedCopy {
            CloneMode::Copy
        } else {
            t.plan.requested_mode
        };
        let filter = make_entry_filter(t.path.clone(), t.excludes.clone());
        let mut req = o.request(engine, &t.source, &dst).mode(req_mode);
        if t.pnpm_restore {
            req = req.internal_junctions(src_root.to_path_buf(), ws.path.clone());
        }
        if t.allow_internal_hardlinks {
            req = req.allow_internal_hardlinks();
        }
        let executed = req.filtered_detailed(filter, Some(&t.signature))?;
        t.plan = executed.plan;
        t.actual = executed.actual;
        // Baseline 内部普通文件带有 OS 只读保护属性，克隆到派生工作空间后需在受控句柄上安全清除只读属性，
        // 以确保后续构建工具与 pnpm 元数据重写可正常写入，且不影响 Baseline 本身。
        if matches!(src, CacheSource::Baseline(_)) {
            let dst_pin = same(&dst, &ws.management.volume)?;
            let dst_id = id(dst_pin.last())?;
            set_tree_readonly_verified(dst_pin.last(), &dst_id, false, &o.cancel)?;
        }
        if t.pnpm_restore {
            for j in &executed.junctions {
                verify_targets.push(j.target_rel.clone());
            }
            pnpm::rebase_metadata(src_root, &ws.path, &t.path)?;
        }
        o.cancel.check()?;
    }
    // 所有缓存条目发布完成后，重建来自 Baseline 的跨目录工作区 Junction，并统一在目标工作空间身份链内复验所有目标。
    let ws_root_chain = same(&ws.path, &ws.management.volume)?;
    let ws_root_id = id(ws_root_chain.last())?;
    if let CacheSource::Baseline(bl) = src {
        for t in &ws.transfers {
            if !t.pnpm_restore {
                continue;
            }
            if let Some(entry) = bl.entries.get(&t.path) {
                for (j_rel, target_rel) in &entry.workspace_junctions {
                    o.cancel.check()?;
                    crate::storage::materialize_workspace_junction(
                        &ws.path,
                        &t.path,
                        j_rel,
                        target_rel,
                        &ws_root_id,
                    )?;
                    verify_targets.push(target_rel.clone());
                }
            }
        }
    }
    crate::storage::verify_junction_targets_in_boundary(&ws.path, &ws_root_id, &verify_targets)?;
    match src {
        CacheSource::Worktree(p) => repo.check_source(p)?,
        CacheSource::Baseline(bl) => {
            let root_pin = same(&bl.root, &ws.management.volume)?;
            if id(root_pin.last())? != bl.root_id {
                return Err(unsafe_path("受管 Baseline 身份已改变").at(&bl.root));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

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

    fn init_repo_with_files(files: &[(&str, &str)]) -> (tempfile::TempDir, Repo) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git_run(dir, &["init", "-b", "main"]);
        git_run(dir, &["config", "user.name", "Test"]);
        git_run(dir, &["config", "user.email", "test@example.com"]);
        for (rel, content) in files {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(full, content).unwrap();
        }
        git_run(dir, &["add", "."]);
        git_run(dir, &["commit", "-m", "init"]);
        let repo = Repo::load(&Options {
            repo: dir.to_path_buf(),
            ..Options::default()
        })
        .unwrap();
        (tmp, repo)
    }

    #[test]
    fn only_verified_outputs() {
        for path in [
            ".nsh/Toolchain",
            ".nsh/toolchain",
            ".nsh/other",
            ".nsh/out/extra",
            ".nsh/.env",
        ] {
            assert!(!nsh_output(path));
        }
        for path in ["target", ".nsh/out", ".nsh/rust-describe"] {
            assert!(nsh_output(path));
        }
        assert!(!check_entry(Path::new("node_modules/.ViTe/deps")).unwrap());
        assert!(check_entry(Path::new(".env/target")).is_err());
    }

    #[test]
    fn task_entry_points() {
        let mut p = Project {
            id: "build".into(),
            root: ".".into(),
            kind: "cargo".into(),
            evidence: "Cargo.toml".into(),
            frameworks: vec![],
        };
        let args = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert!(matches_task(&p, &args("cargo build --release")));
        assert!(matches_task(&p, &args("cargo build --target-dir other")));
        assert!(matches_task(
            &p,
            &args("cargo build --release --target-dir custom-cache")
        ));
        assert!(!matches_task(
            &p,
            &args("cargo build --target-dir ../escape")
        ));
        assert!(!matches_task(&p, &args("cargo build --target-dir C:/abs")));
        assert!(!matches_task(&p, &args("cargo clean")));

        p.kind = "nsh".into();
        assert!(matches_task(&p, &args("node scripts/nsh.mjs build")));
        assert!(!matches_task(&p, &args("node scripts/nsh.mjs package")));
        assert!(!matches_task(&p, &args("node unrelated.js")));

        p.kind = "maven".into();
        assert!(matches_task(&p, &args("mvn compile")));
        assert!(matches_task(&p, &args("mvn package")));
        assert!(!matches_task(&p, &args("mvn deploy")));

        p.kind = "gradle".into();
        assert!(matches_task(&p, &args("gradle build")));
        assert!(!matches_task(&p, &args("gradle publish")));

        p.kind = "cmake".into();
        assert!(matches_task(&p, &args("cmake -B build")));
        assert!(matches_task(&p, &args("cmake --build build")));
        assert!(matches_task(
            &p,
            &args("cmake --build out/rel --config Release")
        ));
        assert!(!matches_task(&p, &args("cmake --build ../escape")));

        p.kind = "go".into();
        assert!(matches_task(&p, &args("go build ./...")));
        assert!(matches_task(&p, &args("go build ./cmd/app")));
        assert!(!matches_task(&p, &args("go build -o /tmp/bin")));
    }

    #[test]
    fn merged_paths() {
        for p in ["TARGET", "target/file", "target/sub/file"] {
            assert!(conflict("target", &[p.into()]).is_err())
        }
        assert!(conflict("target/sub", &["target".into()]).is_err());
        assert!(conflict("target", &["target2".into()]).is_ok());
        assert!(check_entry(Path::new("a/.env.local")).is_err());
        assert!(!check_entry(Path::new(".cargo-lock")).unwrap());
    }

    #[test]
    fn glob_matching_and_validation_and_sensitive_priority() {
        let g_logs = GlobPattern::parse("**/logs/**").unwrap();
        assert!(g_logs.matches("logs"));
        assert!(g_logs.matches("frontend/logs"));
        assert!(g_logs.matches("frontend/LOGS/app.log"));
        assert!(!g_logs.matches("frontend/mylogs/app.log"));

        let g_star = GlobPattern::parse("tools/*.tmp").unwrap();
        assert!(g_star.matches("tools/a.tmp"));
        assert!(g_star.matches("TOOLS/Build.TMP"));
        assert!(!g_star.matches("tools/sub/a.tmp"));

        let g_under = GlobPattern::parse_under_root("tools", "**/.cargo-lock").unwrap();
        assert!(g_under.matches("tools/.cargo-lock"));
        assert!(g_under.matches("tools/custom-cache/.cargo-lock"));
        assert!(!g_under.matches("other/.cargo-lock"));

        // 拒绝不安全 glob 语法
        for bad in [
            "",
            "/abs/path",
            "a//b",
            "../secret",
            "a/../b",
            "C:/foo/*",
            "\\\\server\\share\\a",
            "a\\b",
            "file:ads",
            "CON",
            "CON.*",
            "foo.",
            "foo ",
            "a**b",
        ] {
            assert!(GlobPattern::parse(bad).is_err(), "应拒绝非法模式: {bad}");
        }

        // 即使配置排除了 **/.env 和 **/*.pem，内置敏感检查依然最高优先级硬拒绝
        let excludes = vec![
            GlobPattern::parse("**/.env").unwrap(),
            GlobPattern::parse("**/.env.*").unwrap(),
            GlobPattern::parse("**/*.pem").unwrap(),
            GlobPattern::parse("**/logs/**").unwrap(),
        ];
        assert!(check_entry_with_excludes(Path::new("frontend/.env"), &excludes).is_err());
        assert!(check_entry_with_excludes(Path::new("frontend/.env.local"), &excludes).is_err());
        assert!(check_entry_with_excludes(Path::new("certs/server.pem"), &excludes).is_err());
        assert!(check_entry_with_excludes(Path::new(".git/config"), &excludes).is_err());

        // 正常配置排除与内置临时排除取并集
        assert!(
            !check_entry_with_excludes(Path::new("frontend/logs/debug.log"), &excludes).unwrap()
        );
        assert!(!check_entry_with_excludes(Path::new("frontend/.vite/deps"), &excludes).unwrap());
        assert!(check_entry_with_excludes(Path::new("frontend/dist/index.js"), &excludes).unwrap());

        // make_entry_filter 把传输根目录内的子路径正确还原为仓库相对路径
        let mut filter = make_entry_filter("frontend/node_modules".into(), excludes);
        assert!(!filter(Path::new("pkg/logs/a.txt")).unwrap());
        assert!(filter(Path::new("pkg/.env.prod")).is_err());
        assert!(filter(Path::new("pkg/index.js")).unwrap());
    }

    #[test]
    fn full_config_parsing_and_unknown_key_rejection() {
        let full_toml = r#"
version = 1
[workspace]
profiles = ["nodejs", "dotnet", "rust"]
tasks = ["web", "tool"]
[storage]
mode = "auto"
fallback = ["standard"]
allow_data_copy = true
[baseline]
selection = "explicit"
version = "local-42"
[exclude]
paths = ["**/.env", "**/.env.*", "**/logs/**", "**/.vite/**"]

[[task]]
id = "web"
root = "frontend"
command = ["npm", "run", "build"]
inherit = ["node_modules"]
required = false
compatibility = ["toolchain", "lock_graph", "platform", "install_options"]
activity = ["managed_writer"]

[[task]]
id = "tool"
root = "tools"
command = ["cargo", "build", "--target-dir", "custom-cache"]
inherit = ["custom-cache"]
exclude = ["**/.cargo-lock", "**/tmp/**"]
activity = ["managed_writer", "cargo_profile_lock"]
compatibility = ["toolchain", "flags", "lock_graph"]
"#;
        let (_tmp, repo) = init_repo_with_files(&[
            (".yug-workspace.toml", full_toml),
            ("frontend/package.json", r#"{"name":"web"}"#),
            ("frontend/package-lock.json", "{}"),
            (
                "tools/Cargo.toml",
                "[package]\nname=\"t\"\nversion=\"0.1.0\"\n",
            ),
            ("tools/Cargo.lock", "version = 3\n"),
        ]);
        let mut tasks = vec![];
        let mut warnings = vec![];
        let parsed = parse_full_config(&repo, true, &mut tasks, &mut warnings).unwrap();
        assert!(parsed.loaded);
        assert_eq!(parsed.profiles, vec!["nodejs", "dotnet", "rust"]);
        assert_eq!(tasks, vec!["web", "tool"]);
        assert_eq!(parsed.storage.mode, Some(Mode::Auto));
        assert_eq!(parsed.storage.fallback, vec![Mode::Standard]);
        assert_eq!(parsed.storage.allow_data_copy, Some(true));
        assert_eq!(parsed.baseline.selection.as_deref(), Some("explicit"));
        assert_eq!(parsed.baseline.version.as_deref(), Some("local-42"));
        assert_eq!(parsed.global_excludes.len(), 4);
        assert_eq!(parsed.tasks.len(), 2);

        // 自定义 --target-dir 候选允许 custom-cache，但不允许未配置的 target
        let projects = discover(&repo).unwrap();
        let tool_proj = projects.iter().find(|p| p.root == "tools").unwrap();
        let tool_spec = parsed.tasks.iter().find(|t| t.id == "tool").unwrap();
        assert!(candidate_for_task(
            tool_proj,
            "custom-cache",
            &repo,
            Some(tool_spec)
        ));
        assert!(!candidate_for_task(
            tool_proj,
            "target",
            &repo,
            Some(tool_spec)
        ));
        // 未提供 task spec 时仍按默认 target
        assert!(candidate(tool_proj, "target", &repo));
        assert!(!candidate(tool_proj, "custom-cache", &repo));

        // 未知 compatibility 键拒绝
        let bad_compat = r#"
version = 1
[[task]]
id = "t1"
root = "."
command = ["cargo", "build"]
compatibility = ["unknown_dim"]
"#;
        let (_t2, repo2) = init_repo_with_files(&[(".yug-workspace.toml", bad_compat)]);
        assert!(parse_full_config(&repo2, true, &mut vec![], &mut vec![]).is_err());

        // 未知 activity 键拒绝
        let bad_act = r#"
version = 1
[[task]]
id = "t1"
root = "."
command = ["cargo", "build"]
activity = ["arbitrary_script"]
"#;
        let (_t3, repo3) = init_repo_with_files(&[(".yug-workspace.toml", bad_act)]);
        assert!(parse_full_config(&repo3, true, &mut vec![], &mut vec![]).is_err());

        // 非法 baseline.selection 拒绝
        let bad_sel = r#"
version = 1
[baseline]
selection = "latest"
"#;
        let (_t4, repo4) = init_repo_with_files(&[(".yug-workspace.toml", bad_sel)]);
        assert!(parse_full_config(&repo4, true, &mut vec![], &mut vec![]).is_err());

        // 未知顶层字段拒绝（deny_unknown_fields）
        let bad_field = r#"
version = 1
extra = true
"#;
        let (_t5, repo5) = init_repo_with_files(&[(".yug-workspace.toml", bad_field)]);
        assert!(parse_full_config(&repo5, true, &mut vec![], &mut vec![]).is_err());
    }

    #[test]
    fn p2_stacks_discovery_and_default_disabled_inheritance() {
        let (_tmp, repo) = init_repo_with_files(&[
            ("java-app/pom.xml", "<project/>"),
            ("gradle-app/build.gradle.kts", "plugins {}"),
            ("py-app/pyproject.toml", "[project]\nname='py'\n"),
            (
                "cpp-app/CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.20)",
            ),
            ("go-app/go.mod", "module example.com/demo\n"),
            // 以下嵌套在排除目录内的标记必须忽略
            ("build/nested/CMakeLists.txt", "ignored"),
            (".venv/lib/pyproject.toml", "ignored"),
            (".gradle/sub/build.gradle", "ignored"),
            ("node_modules/pkg/pom.xml", "ignored"),
        ]);

        let projects = discover(&repo).unwrap();
        let mut kinds: Vec<(&str, &str)> = projects
            .iter()
            .map(|p| (p.root.as_str(), p.kind.as_str()))
            .collect();
        kinds.sort();
        assert_eq!(
            kinds,
            vec![
                ("cpp-app", "cmake"),
                ("go-app", "go"),
                ("gradle-app", "gradle"),
                ("java-app", "maven"),
                ("py-app", "python"),
            ]
        );

        for p in &projects {
            // 默认不开启自动缓存继承
            assert!(task_inherit_paths(p, None).is_empty());
            assert!(!candidate(p, "target", &repo));
            assert!(!candidate(p, "build", &repo));
            assert!(!candidate(p, ".venv", &repo));
            let cmd = suggest(p, &repo);
            match p.kind.as_str() {
                "maven" => assert_eq!(cmd, vec!["mvn", "compile"]),
                "gradle" => assert_eq!(cmd, vec!["gradle", "build"]),
                "cmake" => assert_eq!(cmd, vec!["cmake", "-B", "build"]),
                "go" => assert_eq!(cmd, vec!["go", "build", "./..."]),
                "python" => assert!(cmd.is_empty()),
                other => panic!("意外的技术栈: {other}"),
            }
        }
    }

    #[test]
    fn pnpm_candidate_requires_trusted_explicit_config_and_lockfile() {
        let cfg_toml = r#"
version = 1
[workspace]
tasks = ["web"]
[[task]]
id = "web"
root = "."
command = ["pnpm", "install"]
inherit = ["node_modules", "apps/site/node_modules"]
"#;
        let (_tmp, repo) = init_repo_with_files(&[
            (".yug-workspace.toml", cfg_toml),
            (
                "package.json",
                r#"{"name":"root","packageManager":"pnpm@10.27.0"}"#,
            ),
            ("pnpm-workspace.yaml", "packages:\n  - 'apps/*'\n"),
            ("pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
            ("apps/site/package.json", r#"{"name":"site"}"#),
        ]);
        let projects = discover(&repo).unwrap();
        let root_pnpm = projects.iter().find(|p| p.root == ".").unwrap();
        assert_eq!(root_pnpm.kind, "pnpm");

        // MVP 默认行为：无配置 spec 时不继承 node_modules
        assert!(task_inherit_paths(root_pnpm, None).is_empty());
        assert!(!candidate(root_pnpm, "node_modules", &repo));

        // 受信任配置显式声明 inherit 且存在受控普通 pnpm-lock.yaml 时允许进入候选
        let mut tasks = vec![];
        let mut warnings = vec![];
        let parsed = parse_full_config(&repo, true, &mut tasks, &mut warnings).unwrap();
        let spec = parsed.tasks.first().unwrap();
        assert!(candidate_for_task(
            root_pnpm,
            "node_modules",
            &repo,
            Some(spec)
        ));
        assert!(candidate_for_task(
            root_pnpm,
            "apps/site/node_modules",
            &repo,
            Some(spec)
        ));
        // 未声明或无 package.json 的目录拒绝
        assert!(!candidate_for_task(
            root_pnpm,
            "apps/missing/node_modules",
            &repo,
            Some(spec)
        ));
    }

    fn dummy_workspace(repo: &Repo) -> Workspace {
        let cap = capabilities(Chain::plain(&repo.path).unwrap().last()).unwrap();
        Workspace {
            workspace_id: "test-ws-0001".into(),
            name: "test-ws".into(),
            path: repo.path.parent().unwrap().join("dst-ws"),
            project: repo.key.clone(),
            repo: repo.path.clone(),
            commit: repo.oid.clone(),
            branch: None,
            management: Initialization {
                volume: cap.volume,
                root: repo.path.parent().unwrap().join(".yug-test"),
                needs_init: false,
                initialized: true,
            },
            requested_mode: Mode::CachedCopy,
            actual_mode: Mode::Standard,
            baseline_id: None,
            projects: vec![],
            tasks: vec![],
            transfers: vec![],
            next_actions: vec![],
            warnings: vec![],
            directory_created: false,
            workspace_created: false,
            preparation_required: false,
            source_ready: false,
            cache_complete: false,
        }
    }

    #[test]
    fn plan_applies_profiles_filter_excludes_target_dir_and_pnpm_flag() {
        let cfg_toml = r#"
version = 1
[workspace]
profiles = ["rust", "nodejs"]
tasks = ["tool", "web"]
[exclude]
paths = ["**/logs/**"]

[[task]]
id = "tool"
root = "tools"
command = ["cargo", "build", "--release", "--target-dir", "custom-cache"]
inherit = ["custom-cache"]
exclude = ["**/tmp/**"]

[[task]]
id = "web"
root = "frontend"
command = ["pnpm", "install"]
inherit = ["node_modules"]
"#;
        let (tmp, repo) = init_repo_with_files(&[
            (".yug-workspace.toml", cfg_toml),
            (
                ".gitignore",
                "tools/custom-cache/\nfrontend/node_modules/\n",
            ),
            (
                "tools/Cargo.toml",
                "[package]\nname=\"t\"\nversion=\"0.1.0\"\n",
            ),
            ("tools/Cargo.lock", "version = 3\n"),
            (
                "frontend/package.json",
                r#"{"name":"web","packageManager":"pnpm@10.27.0"}"#,
            ),
            ("frontend/pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
            ("go-svc/go.mod", "module example.com/svc\n"),
        ]);

        // 在来源工作树中准备受排除和保留的缓存文件（已被 .gitignore 忽略，保持工作树干净）
        let custom_cache = tmp.path().join("tools/custom-cache");
        std::fs::create_dir_all(custom_cache.join("release")).unwrap();
        std::fs::create_dir_all(custom_cache.join("tmp")).unwrap();
        std::fs::create_dir_all(custom_cache.join("logs")).unwrap();
        std::fs::write(custom_cache.join("release/app.bin"), b"1234567890").unwrap(); // 10 B
        std::fs::write(custom_cache.join("tmp/scratch.dat"), b"ignored-by-task").unwrap();
        std::fs::write(custom_cache.join("logs/build.log"), b"ignored-by-global").unwrap();

        let nm = tmp.path().join("frontend/node_modules");
        std::fs::create_dir_all(nm.join("pkg")).unwrap();
        std::fs::write(nm.join("pkg/index.js"), b"module.exports = 1;").unwrap(); // 19 B

        let engine = Engine::new();
        let opts = Options {
            repo: repo.path.clone(),
            mode: Mode::CachedCopy,
            source: Some(repo.path.clone()),
            source_stable: true,
            trust_config: true,
            ..Options::default()
        };
        let mut ws = dummy_workspace(&repo);
        let src = plan(&engine, &repo, &opts, &mut ws).unwrap();
        assert!(src.is_some());

        // [workspace].profiles = ["rust", "nodejs"] 过滤掉了 go-svc
        assert!(ws.projects.iter().all(|p| p.kind != "go"));
        assert_eq!(ws.projects.len(), 2);
        assert_eq!(ws.actual_mode, Mode::CachedCopy);
        assert_eq!(ws.transfers.len(), 2);

        let cargo_tr = ws
            .transfers
            .iter()
            .find(|t| t.path == "tools/custom-cache")
            .unwrap();
        assert!(!cargo_tr.pnpm_restore);
        // 仅包含 release/app.bin (10 B)，排除了 tmp/ 和 logs/
        assert_eq!(cargo_tr.plan.planned.logical_bytes, 10);

        let pnpm_tr = ws
            .transfers
            .iter()
            .find(|t| t.path == "frontend/node_modules")
            .unwrap();
        assert!(pnpm_tr.pnpm_restore);
        assert_eq!(pnpm_tr.plan.planned.logical_bytes, 19);

        // 在缓存中放入敏感文件 .env，即使被 [exclude] 覆盖也必须硬拒绝
        std::fs::write(custom_cache.join(".env"), b"SECRET=1").unwrap();
        let mut ws_err = dummy_workspace(&repo);
        let err = plan(&engine, &repo, &opts, &mut ws_err).unwrap_err();
        assert_eq!(err.code, "PATH_UNSAFE");
    }

    #[test]
    fn plan_respects_explicit_baseline_selection_without_version_in_auto_mode() {
        let cfg_toml = r#"
version = 1
[baseline]
selection = "explicit"
"#;
        let (_tmp, repo) = init_repo_with_files(&[
            (".yug-workspace.toml", cfg_toml),
            (
                "Cargo.toml",
                "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
            ),
            ("Cargo.lock", "version = 3\n"),
        ]);
        let engine = Engine::new();
        let opts = Options {
            repo: repo.path.clone(),
            mode: Mode::Auto,
            trust_config: true,
            ..Options::default()
        };
        let mut ws = dummy_workspace(&repo);
        let src = plan(&engine, &repo, &opts, &mut ws).unwrap();
        assert!(src.is_none());
        assert_eq!(ws.actual_mode, Mode::Standard);
        assert!(ws.warnings.iter().any(|w| w.contains("显式选择 Baseline")));
    }
}
