use super::*;
use std::collections::BTreeSet;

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
    #[serde(skip)]
    signature: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u32,
    #[serde(default)]
    task: Vec<Task>,
    #[serde(default)]
    workspace: Defaults,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Defaults {
    #[serde(default)]
    tasks: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Task {
    id: String,
    root: String,
    command: Vec<String>,
    #[serde(default)]
    inherit: Vec<String>,
    #[serde(default)]
    required: bool,
}

fn discover(repo: &Repo) -> Result<Vec<Project>> {
    let mut projects = vec![];
    for file in &repo.files {
        let (root, base) = file.rsplit_once('/').unwrap_or((".", file));
        if root
            .split('/')
            .any(|p| matches!(p, "target" | "node_modules" | "bin" | "obj" | ".nsh"))
            || repo.special.contains(file)
        {
            continue;
        }
        let mut frameworks = vec![];
        let kind = match base {
            "Cargo.toml" => "cargo",
            "nsh.json" => "nsh",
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
fn join(root: &str, path: &str) -> String {
    if root == "." {
        path.into()
    } else {
        format!("{root}/{path}")
    }
}
fn regular(repo: &Repo, root: &str, name: &str) -> bool {
    let file = join(root, name);
    repo.files.contains(&file) && !repo.special.contains(&file)
}
fn matches_task(p: &Project, command: &[String]) -> bool {
    let args = command.iter().map(String::as_str).collect::<Vec<_>>();
    match (p.kind.as_str(), args.as_slice()) {
        ("cargo", ["cargo", "build"] | ["cargo", "build", "--release"])
        | ("nsh", ["node", "scripts/nsh.mjs", "build"])
        | ("npm", ["npm", "ci"] | ["npm", "run", "build"])
        | ("pnpm", ["pnpm", "install"] | ["pnpm", "run", "build"])
        | ("yarn", ["yarn", "install"] | ["yarn", "build"])
        | ("dotnet", ["dotnet", "build" | "restore"]) => true,
        ("dotnet", ["dotnet", "build" | "restore", file]) => {
            p.evidence.rsplit('/').next() == Some(*file)
        }
        _ => false,
    }
}
fn suggest(p: &Project, repo: &Repo) -> Vec<String> {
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
        _ => vec![],
    }
    .into_iter()
    .map(String::from)
    .collect()
}
fn check_entry(p: &Path) -> Result<bool> {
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
        if matches!(n.as_str(), ".cargo-lock" | ".vite" | ".cache") {
            return Ok(false);
        }
    }
    Ok(true)
}
fn config(repo: &Repo, o: &Options, ws: &mut Workspace) -> Result<Vec<Task>> {
    let file = ".yug-workspace.toml";
    if !repo.files.iter().any(|p| p == file) {
        return Ok(vec![]);
    }
    if !o.trust_config {
        ws.warnings.push("未授权目标提交的项目配置，已忽略".into());
        return Ok(vec![]);
    }
    if repo.special.iter().any(|p| p == file) {
        return Err(unsafe_path("配置不能是链接"));
    }
    let cfg: Config = toml::from_str(&repo.blob(file)?)
        .map_err(|_| invalid("项目 TOML 无效或包含未支持的字段"))?;
    if cfg.version != 1 {
        return Err(invalid("配置版本必须为 1"));
    }
    let mut keys = BTreeSet::new();
    for t in &cfg.task {
        if t.root != "." {
            relative(&t.root)?
        }
        if t.id.is_empty() || !keys.insert(&t.id) || t.command.is_empty() {
            return Err(invalid("任务 ID 重复或任务参数不完整"));
        }
        for p in &t.inherit {
            relative(p)?
        }
    }
    if ws.tasks.is_empty() {
        ws.tasks = cfg.workspace.tasks
    }
    Ok(cfg.task)
}
fn nsh_output(path: &str) -> bool {
    matches!(path, "target" | ".nsh/rust-describe" | ".nsh/out")
}
fn candidate(p: &Project, path: &str, repo: &Repo) -> bool {
    let tracked = |n: &str| regular(repo, &p.root, n);
    match p.kind.as_str() {
        "cargo" => path == "target" && tracked("Cargo.lock"),
        "nsh" => tracked("scripts/nsh.mjs") && nsh_output(path),
        "npm" => path == "node_modules" && tracked("package-lock.json"),
        _ => false,
    }
}
fn conflict(path: &str, files: &[String]) -> Result<()> {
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
pub(super) fn plan(engine: &Engine, repo: &Repo, o: &Options, ws: &mut Workspace) -> Result<()> {
    o.cancel.check()?;
    ws.projects = discover(repo)?;
    ws.tasks = o.tasks.clone();
    let cfg = config(repo, o, ws)?;
    ws.tasks.sort();
    ws.tasks.dedup();
    let source = if o.mode != Mode::Standard {
        if ws.tasks.is_empty() || !o.source_stable {
            return Err(invalid(
                "继承须选择任务并确认来源已停写且工具链、参数与产物兼容",
            ));
        }
        let p = local(
            o.source
                .as_deref()
                .ok_or_else(|| invalid("继承须指定来源工作树"))?,
        )?;
        same(&p, &ws.management.volume)?;
        repo.check_source(&p)?;
        Some(p)
    } else {
        None
    };
    let mut required = false;
    let mut actions = vec![];
    let mut selections = vec![];
    if ws.tasks.is_empty() {
        for p in &ws.projects {
            selections.push((p.id.clone(), p, None))
        }
    } else {
        for task in &ws.tasks {
            let spec = cfg.iter().find(|t| t.id == *task);
            let mut matches = ws.projects.iter().filter(|p| match spec {
                Some(t) => p.root == t.root && matches_task(p, &t.command),
                None => p.id == *task,
            });
            let p = matches
                .next()
                .ok_or_else(|| invalid("未找到匹配任务，先预览项目 ID 或检查配置").at(task))?;
            if matches.next().is_some() {
                return Err(invalid("任务对应多个项目，请明确指定"));
            }
            selections.push((task.clone(), p, spec))
        }
    }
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
        if let Some(src) = &source {
            let needed = spec.is_some_and(|t| t.required);
            required |= needed;
            let paths = spec
                .map(|t| t.inherit.clone())
                .unwrap_or_else(|| match p.kind.as_str() {
                    "cargo" | "nsh" => vec!["target".into()],
                    "npm" => vec!["node_modules".into()],
                    _ => vec![],
                });
            if paths.is_empty() && needed {
                return Err(invalid("必要任务缺少可继承项"));
            }
            for dir in paths {
                let path = join(&p.root, &dir);
                if !check_entry(Path::new(&path))? || !candidate(p, &dir, repo) {
                    if needed || spec.is_some() {
                        return Err(Error::new(
                            "INCOMPATIBLE_CACHE",
                            "plan",
                            "未支持的产物或缺少受控锁文件",
                        )
                        .at(path));
                    }
                    reason = "兼容性未知，须重新准备";
                    continue;
                }
                conflict(&path, &repo.files)?;
                if let Some(existing) = ws.transfers.iter_mut().find(|t| t.path == path) {
                    existing.tasks.push(task.clone());
                    npm_cache = p.kind == "npm";
                    continue;
                }
                conflict(
                    &path,
                    &ws.transfers
                        .iter()
                        .map(|t| t.path.clone())
                        .collect::<Vec<_>>(),
                )?;
                let from = src.join(&path);
                match Chain::open(&from) {
                    Err(e) if !needed && e.os_code == Some(2) => {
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
                let mode = if o.mode == Mode::CachedCopy {
                    CloneMode::Copy
                } else {
                    CloneMode::Auto
                };
                // 预览时目标树还不存在，用来源同卷的未占用兄弟名估算，实际路径另做冲突检查。
                let preview = src.join(format!(".yug-preview-{}", ws.workspace_id));
                let (plan, signature, _) = o
                    .request(engine, &from, &preview)
                    .mode(mode)
                    .filtered(check_entry, None)?;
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
                reason = "缓存已纳入计划，仍由工具判定是否重建";
                ws.transfers.push(Transfer {
                    tasks: vec![task.clone()],
                    source: from,
                    path,
                    plan,
                    signature,
                    actual: None,
                });
            }
        }
        let mut command = suggest(p, repo);
        if p.kind == "cargo"
            && let Some(spec) = spec
        {
            command = spec.command.clone();
        }
        if command.is_empty() {
            reason = match p.kind.as_str() {
                "npm" => "缺少受控的普通 package-lock.json，请确认安装方式",
                "nsh" => "缺少受控的 scripts/nsh.mjs，请确认构建入口",
                _ => "请确认项目声明、包管理器及锁文件后再准备依赖",
            };
        }
        actions.push((
            npm_cache,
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
        Mode::Auto if o.allow_copy && !ws.transfers.is_empty() => {
            ws.warnings
                .push("无可共享整簇，按显式授权改用 CachedCopy".into());
            Mode::CachedCopy
        }
        Mode::Auto if !required => {
            ws.warnings.push("无可共享的范围，回退 Standard".into());
            ws.transfers.clear();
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
    for (npm_cache, mut action) in actions {
        if npm_cache && ws.actual_mode != Mode::Standard {
            action.kind = "manual";
            action.command.clear();
            action.reason = "安装树继承不能证明依赖完整，请验证依赖，缺失时执行 npm ci".into();
        } else if ws.actual_mode == Mode::Standard
            && o.mode == Mode::Auto
            && action.kind == "command"
        {
            action.reason = "已回退 Standard，请重新准备".into();
        }
        ws.next_actions.push(action);
    }
    ws.preparation_required = !ws.next_actions.is_empty() || !repo.special.is_empty();
    Ok(())
}
pub(super) fn execute(engine: &Engine, repo: &Repo, o: &Options, ws: &mut Workspace) -> Result<()> {
    if ws.transfers.is_empty() {
        return Ok(());
    }
    let src = local(o.source.as_deref().ok_or_else(|| invalid("缺少来源"))?)?;
    repo.check_source(&src)?;
    for t in &ws.transfers {
        o.cancel.check()?;
        let dst = ws.path.join(&t.path);
        let root = Chain::open(&ws.path)?;
        let mut cursor = ws.path.clone();
        for component in Path::new(&t.path).parent().unwrap().iter() {
            cursor.push(component);
            mkdir(&cursor, false)?;
        }
        let pin = same(parent(&dst)?, &ws.management.volume)?;
        if !pin.ids.contains(&id(root.last())?) {
            return Err(unsafe_path("目标逃逸"));
        }
        absent(pin.last(), leaf(&dst)?)?;
    }
    for t in &mut ws.transfers {
        o.cancel.check()?;
        let dst = ws.path.join(&t.path);
        let (actual_plan, _, actual) = o
            .request(engine, &t.source, &dst)
            .mode(t.plan.requested_mode)
            .filtered(check_entry, Some(&t.signature))?;
        t.plan = actual_plan;
        t.actual = actual;
        o.cancel.check()?;
    }
    repo.check_source(&src)?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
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
        assert!(!matches_task(&p, &args("cargo clean")));
        assert!(!matches_task(&p, &args("cargo build --target-dir other")));
        p.kind = "nsh".into();
        assert!(matches_task(&p, &args("node scripts/nsh.mjs build")));
        assert!(!matches_task(&p, &args("node scripts/nsh.mjs package")));
        assert!(!matches_task(&p, &args("node unrelated.js")));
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
}
