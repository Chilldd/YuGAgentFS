use super::*;
use std::process::Command;

fn failure(msg: impl Into<String>) -> Error {
    Error::new("GIT_ERROR", "git", msg)
}
fn command(path: &Path) -> Command {
    let mut c = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            c.env_remove(key);
        }
    }
    c.current_dir(path)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .args([
            "-c",
            "core.hooksPath=NUL",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
            "--no-replace-objects",
        ]);
    c
}
pub fn git(path: &Path, args: &[&str]) -> Result<String> {
    run(command(path), path, args)
}
fn run(mut cmd: Command, path: &Path, args: &[&str]) -> Result<String> {
    let out = cmd
        .args(args)
        .output()
        .map_err(|e| Error::from(e).stage("git"))?;
    if !out.status.success() {
        return Err(failure(format!(
            "git {} 失败，退出码 {:?}",
            args[0],
            out.status.code()
        ))
        .at(path));
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim_end_matches(['\r', '\n']).to_owned())
        .map_err(|_| failure("Git 路径编码无效"))
}
pub fn top(p: &Path) -> Result<PathBuf> {
    let _guard = Chain::open(&local(p)?)?;
    local(Path::new(&git(p, &["rev-parse", "--show-toplevel"])?))
}
fn resolve(repo: &Path, r: &str) -> Result<String> {
    git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{r}^{{commit}}"),
        ],
    )
}
// status 在时间戳变化时也可能启动 clean/process。预检按原始内容保守判断，
// 不进入子模块执行其自己的过滤器。正式检出和检出后的校验保留 Git 转换。
fn preflight_dirty(repo: &Path) -> Result<bool> {
    let names = git(repo, &["config", "--null", "--name-only", "--list"])?;
    let mut cmd = command(repo);
    let mut drivers = std::collections::BTreeSet::new();
    for key in names.split_terminator('\0') {
        if let Some((driver, "clean" | "process")) = key.rsplit_once('.')
            && driver.starts_with("filter.")
            && drivers.insert(driver)
        {
            for setting in ["clean=", "process=", "required=false"] {
                cmd.arg("-c").arg(format!("{driver}.{setting}"));
            }
        }
    }
    Ok(!run(
        cmd,
        repo,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=dirty",
        ],
    )?
    .is_empty())
}
fn dirty(repo: &Path) -> Result<bool> {
    Ok(!git(
        repo,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    )?
    .is_empty())
}
pub struct Repo {
    pub path: PathBuf,
    pub main: PathBuf,
    pub common: PathBuf,
    pub key: String,
    pub oid: String,
    pub files: Vec<String>,
    pub special: Vec<String>,
    pub dirty: bool,
    _pins: Vec<Chain>,
}
impl Repo {
    pub fn load(opts: &Options) -> Result<Self> {
        let path = top(&opts.repo)?;
        let common = local(Path::new(&git(
            &path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?))?;
        let main = common
            .parent()
            .ok_or_else(|| unsafe_path("找不到主仓"))?
            .to_owned();
        if common.file_name().is_none_or(|n| n != ".git") {
            return Err(unsafe_path("仅支持普通主仓及其 Worktree"));
        }
        let pins = vec![
            Chain::open(&path)?,
            Chain::open(&common)?,
            Chain::open(&main)?,
        ];
        let key = format!(
            "{}-{}",
            leaf(&main)?,
            &digest(&format!("{:?}", id(pins[1].last())?))[..12]
        );
        name(&key)?;
        if opts.branch.is_some() && opts.new_branch.is_some() {
            return Err(invalid("不能同时使用已有和新建分支"));
        }
        if let Some(b) = opts.branch.as_ref().or(opts.new_branch.as_ref()) {
            if b.starts_with('-') || b.contains("@{") {
                return Err(invalid("分支名无效"));
            }
            git(&path, &["check-ref-format", &format!("refs/heads/{b}")])
                .map_err(|_| invalid("分支名无效"))?;
            let refs = git(
                &path,
                &["for-each-ref", "--format=%(refname)", "refs/heads"],
            )?;
            let exists = refs
                .lines()
                .any(|r| r.eq_ignore_ascii_case(&format!("refs/heads/{b}")));
            if exists != opts.branch.is_some() {
                return Err(failure("已有分支不存在或新分支名称已被使用"));
            }
            if git(&path, &["worktree", "list", "--porcelain", "-z"])?
                .split('\0')
                .any(|line| line == format!("branch refs/heads/{b}"))
            {
                return Err(Error::new("BRANCH_IN_USE", "git", "分支已被其他工作树占用"));
            }
        }
        let oid = if let Some(b) = &opts.branch {
            let oid = resolve(&path, &format!("refs/heads/{b}"))?;
            if let Some(r) = &opts.from
                && resolve(&path, r)? != oid
            {
                return Err(invalid("分支与来源版本冲突"));
            }
            oid
        } else {
            resolve(&path, opts.from.as_deref().unwrap_or("HEAD"))?
        };
        let mut files = vec![];
        let mut special = vec![];
        let mut seen = TreePaths::default();
        for row in git(&path, &["ls-tree", "-rz", &oid])?.split_terminator('\0') {
            let (meta, file) = row
                .split_once('\t')
                .ok_or_else(|| failure("目标树记录无效"))?;
            seen.insert(file)?;
            if meta.starts_with("120000") || meta.starts_with("160000") {
                special.push(file.into())
            }
            files.push(file.into())
        }
        let dirty = preflight_dirty(&path)?;
        Ok(Self {
            path,
            main,
            common,
            key,
            oid,
            files,
            special,
            dirty,
            _pins: pins,
        })
    }
    pub fn blob(&self, file: &str) -> Result<String> {
        git(&self.path, &["show", &format!("{}:{file}", self.oid)])
    }
    pub fn check_source(&self, path: &Path) -> Result<()> {
        let root = top(path)?;
        if id(Chain::open(&root)?.last())? != id(Chain::open(path)?.last())?
            || id(Chain::open(&local(Path::new(&git(
                path,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?))?)?
            .last())?
                != id(Chain::open(&self.common)?.last())?
            || resolve(path, "HEAD")? != self.oid
            || preflight_dirty(path)?
        {
            return Err(Error::new(
                "SOURCE_CHANGED",
                "plan",
                "缓存来源必须是本仓库干净、同一提交的工作树",
            )
            .at(path));
        }
        Ok(())
    }
    pub fn checkout(&self, opts: &Options, dst: &Path) -> Result<()> {
        let mut args = vec!["worktree", "add"];
        if let Some(b) = &opts.new_branch {
            args.extend(["-b", b])
        } else if opts.branch.is_none() {
            args.push("--detach")
        }
        args.extend([
            "--",
            dst.to_str().ok_or_else(|| unsafe_path("路径编码异常"))?,
            opts.branch.as_deref().unwrap_or(&self.oid),
        ]);
        git(&self.path, &args)?;
        Ok(())
    }
    pub fn verify_checkout(&self, dst: &Path) -> Result<()> {
        if resolve(dst, "HEAD")? != self.oid || dirty(dst)? {
            return Err(failure("检出版本不一致或存在意外修改"));
        }
        Ok(())
    }
}

#[derive(Default)]
struct TreePaths {
    files: std::collections::HashSet<String>,
    directories: std::collections::HashSet<String>,
}
impl TreePaths {
    fn insert(&mut self, file: &str) -> Result<()> {
        relative(file)?;
        let key = file.to_lowercase();
        let conflict = || unsafe_path("目标树存在大小写或文件目录冲突").at(file);
        for (i, _) in key.match_indices('/') {
            let parent = &key[..i];
            if self.files.contains(parent) {
                return Err(conflict());
            }
            self.directories.insert(parent.to_owned());
        }
        if self.directories.contains(&key) || !self.files.insert(key) {
            return Err(conflict());
        }
        Ok(())
    }
}
#[test]
fn windows_tree_conflicts() {
    for (a, b) in [
        ("Config", "config/app"),
        ("foo/bar/a", "FOO/BAR"),
        ("app", "App"),
    ] {
        let mut paths = TreePaths::default();
        paths.insert(a).unwrap();
        assert_eq!(paths.insert(b).unwrap_err().code, "PATH_UNSAFE");
    }
}
