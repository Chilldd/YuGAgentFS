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
pub fn git_version() -> Result<String> {
    let out = Command::new("git")
        .arg("--version")
        .output()
        .map_err(|e| Error::from(e).stage("probe"))?;
    if !out.status.success() {
        return Err(failure("无法获取 Git 版本"));
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim().to_owned())
        .map_err(|_| failure("Git 版本输出编码无效"))
}
fn run_output(mut cmd: Command, path: &Path, args: &[&str]) -> Result<std::process::Output> {
    let out = cmd
        .args(args)
        .output()
        .map_err(|e| Error::from(e).stage("git"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            format!("git {} 失败，退出码 {:?}", args[0], out.status.code())
        } else {
            format!(
                "git {} 失败，退出码 {:?}：{}",
                args[0],
                out.status.code(),
                stderr
            )
        };
        return Err(failure(detail).at(path));
    }
    Ok(out)
}
fn run(cmd: Command, path: &Path, args: &[&str]) -> Result<String> {
    let out = run_output(cmd, path, args)?;
    String::from_utf8(out.stdout)
        .map(|s| s.trim_end_matches(['\r', '\n']).to_owned())
        .map_err(|_| failure("Git 路径编码无效"))
}
fn run_raw(cmd: Command, path: &Path, args: &[&str]) -> Result<String> {
    let out = run_output(cmd, path, args)?;
    String::from_utf8(out.stdout).map_err(|_| failure("Git 输出编码无效"))
}
fn run_combined_lines(cmd: Command, path: &Path, args: &[&str]) -> Result<Vec<String>> {
    let out = run_output(cmd, path, args)?;
    let mut lines = vec![];
    for stream in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(stream);
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_owned());
            }
        }
    }
    Ok(lines)
}
pub fn top(p: &Path) -> Result<PathBuf> {
    let _guard = Chain::open(&local(p)?)?;
    local(Path::new(&git(p, &["rev-parse", "--show-toplevel"])?))
}
pub(crate) fn resolve(repo: &Path, r: &str) -> Result<String> {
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
pub(crate) fn validate_branch_name(repo: &Path, b: &str) -> Result<()> {
    if b.is_empty() || b.starts_with('-') || b.contains("@{") {
        return Err(invalid("分支名无效"));
    }
    git(repo, &["check-ref-format", &format!("refs/heads/{b}")])
        .map_err(|_| invalid("分支名无效"))?;
    Ok(())
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorktreeStatus {
    pub tracked_modified: Vec<String>,
    pub untracked: Vec<String>,
    pub ignored: Vec<String>,
}

/// 精细化工作树状态，供通用当前状态派生与冲突/暂存区检查使用。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DetailedStatus {
    pub conflicted: Vec<String>,
    pub staged: Vec<String>,
    pub staged_deleted: Vec<String>,
    pub unstaged_modified: Vec<String>,
    pub unstaged_deleted: Vec<String>,
    pub untracked: Vec<String>,
    pub ignored: Vec<String>,
}

impl DetailedStatus {
    pub(crate) fn has_conflicts(&self) -> bool {
        !self.conflicted.is_empty()
    }
    pub(crate) fn has_staged(&self) -> bool {
        !self.staged.is_empty() || !self.staged_deleted.is_empty()
    }
    pub(crate) fn is_tracked_dirty(&self, rel: &str) -> bool {
        let cmp = |p: &String| p.eq_ignore_ascii_case(rel);
        self.conflicted.iter().any(cmp)
            || self.staged.iter().any(cmp)
            || self.staged_deleted.iter().any(cmp)
            || self.unstaged_modified.iter().any(cmp)
            || self.unstaged_deleted.iter().any(cmp)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TreeFileEntry {
    pub mode: String,
    pub oid: String,
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct FileGitAttrs {
    pub filter: Option<String>,
    pub text: Option<String>,
    pub eol: Option<String>,
    pub ident: Option<String>,
    pub working_tree_encoding: Option<String>,
}

impl FileGitAttrs {
    /// 严格判断该文件是否存在任何可能改变工作树字节内容的 Git 属性转换。
    /// 只有当 filter/eol/ident/working-tree-encoding 均未启用，且
    /// (text 显式 unset 或 (text 未指定 且 autocrlf == false)) 时，才判定无内容转换。
    pub(crate) fn is_binary_verbatim(&self, autocrlf_enabled: bool) -> bool {
        let is_none_or_unset =
            |v: &Option<String>| matches!(v.as_deref(), None | Some("unspecified") | Some("unset"));
        if !is_none_or_unset(&self.filter)
            || !is_none_or_unset(&self.eol)
            || !is_none_or_unset(&self.ident)
            || !is_none_or_unset(&self.working_tree_encoding)
        {
            return false;
        }
        match self.text.as_deref() {
            Some("unset") => true,
            None | Some("unspecified") => !autocrlf_enabled,
            _ => false,
        }
    }
}

fn command_without_filters(repo: &Path) -> Result<Command> {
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
    Ok(cmd)
}

fn parse_porcelain_status(raw: &str) -> WorktreeStatus {
    let mut status = WorktreeStatus::default();
    let mut tokens = raw.split('\0');
    while let Some(entry) = tokens.next() {
        if entry.len() < 3 {
            continue;
        }
        let bytes = entry.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if bytes[2] != b' ' {
            continue;
        }
        let path = entry[3..].to_owned();
        if x == '?' && y == '?' {
            status.untracked.push(path);
        } else if x == '!' && y == '!' {
            status.ignored.push(path);
        } else {
            status.tracked_modified.push(path);
            if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
                // -z 格式下重命名与复制条目的下一段是原路径，必须消费掉避免误判。
                let _ = tokens.next();
            }
        }
    }
    status
}

fn parse_detailed_status(raw: &str) -> DetailedStatus {
    let mut st = DetailedStatus::default();
    let mut tokens = raw.split('\0');
    while let Some(entry) = tokens.next() {
        if entry.len() < 3 {
            continue;
        }
        let bytes = entry.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if bytes[2] != b' ' {
            continue;
        }
        let path = entry[3..].to_owned();
        if x == '?' && y == '?' {
            st.untracked.push(path);
            continue;
        }
        if x == '!' && y == '!' {
            st.ignored.push(path);
            continue;
        }
        let renamed_old = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            tokens.next().map(str::to_owned)
        } else {
            None
        };
        // Unmerged / conflict states per git-status(1)
        let is_unmerged = matches!(
            (x, y),
            ('D', 'D')
                | ('A', 'U')
                | ('U', 'D')
                | ('U', 'A')
                | ('D', 'U')
                | ('A', 'A')
                | ('U', 'U')
        );
        if is_unmerged {
            st.conflicted.push(path);
            continue;
        }
        if x == 'D' {
            st.staged_deleted.push(path.clone());
        } else if x != ' ' {
            st.staged.push(path.clone());
            if x == 'R'
                && let Some(old_path) = renamed_old
            {
                st.staged_deleted.push(old_path);
            }
        }
        if y == 'D' {
            st.unstaged_deleted.push(path);
        } else if y != ' ' {
            st.unstaged_modified.push(path);
        }
    }
    st
}

pub(crate) fn preflight_detailed_status(repo: &Path) -> Result<DetailedStatus> {
    let cmd = command_without_filters(repo)?;
    let raw = run_raw(
        cmd,
        repo,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=all",
            "--ignore-submodules=dirty",
        ],
    )?;
    Ok(parse_detailed_status(&raw))
}

pub(crate) fn is_sparse_checkout(repo: &Path) -> Result<bool> {
    let out = command(repo)
        .args(["config", "--bool", "core.sparseCheckout"])
        .output()
        .map_err(|e| Error::from(e).stage("git"))?;
    if !out.status.success() {
        return Ok(false);
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .trim()
        .eq_ignore_ascii_case("true"))
}

pub(crate) fn is_autocrlf_enabled(repo: &Path) -> Result<bool> {
    let out = command(repo)
        .args(["config", "core.autocrlf"])
        .output()
        .map_err(|e| Error::from(e).stage("git"))?;
    if !out.status.success() {
        return Ok(false);
    }
    let val = String::from_utf8_lossy(&out.stdout)
        .trim()
        .to_ascii_lowercase();
    Ok(val == "true" || val == "input")
}

/// 批量查询候选路径的 Git attributes（一次子进程调用）。
pub(crate) fn check_attrs_batch(
    repo: &Path,
    paths: &[String],
) -> Result<std::collections::BTreeMap<String, FileGitAttrs>> {
    use std::io::Write;
    use std::process::Stdio;
    let mut map = std::collections::BTreeMap::new();
    if paths.is_empty() {
        return Ok(map);
    }
    let mut cmd = command(repo);
    cmd.args([
        "check-attr",
        "--stdin",
        "-z",
        "filter",
        "text",
        "eol",
        "ident",
        "working-tree-encoding",
        "--",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| Error::from(e).stage("git"))?;
    if let Some(mut stdin) = child.stdin.take() {
        for p in paths {
            stdin
                .write_all(p.as_bytes())
                .and_then(|_| stdin.write_all(&[0]))
                .map_err(|e| Error::from(e).stage("git"))?;
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| Error::from(e).stage("git"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(failure(format!("git check-attr 失败：{stderr}")).at(repo));
    }
    let raw = String::from_utf8(out.stdout).map_err(|_| failure("git check-attr 输出编码无效"))?;
    let mut parts = raw.split('\0');
    while let (Some(path), Some(attr), Some(info)) = (parts.next(), parts.next(), parts.next()) {
        if path.is_empty() {
            break;
        }
        let entry = map
            .entry(path.to_owned())
            .or_insert_with(FileGitAttrs::default);
        match attr {
            "filter" => entry.filter = Some(info.to_owned()),
            "text" => entry.text = Some(info.to_owned()),
            "eol" => entry.eol = Some(info.to_owned()),
            "ident" => entry.ident = Some(info.to_owned()),
            "working-tree-encoding" => entry.working_tree_encoding = Some(info.to_owned()),
            _ => {}
        }
    }
    Ok(map)
}

/// 返回 Index 中所有状态为正常 'H'（排除 assume-unchanged 'h'、skip-worktree 'S'、unmerged 'M' 等）的路径集合。
pub(crate) fn list_normal_index_paths(repo: &Path) -> Result<std::collections::HashSet<String>> {
    let raw = run_raw(command(repo), repo, &["ls-files", "-v", "-z"])?;
    let mut normal = std::collections::HashSet::new();
    for entry in raw.split_terminator('\0') {
        if entry.len() >= 2 && entry.as_bytes()[0] == b'H' && entry.as_bytes()[1] == b' ' {
            normal.insert(entry[2..].to_owned());
        }
    }
    Ok(normal)
}

/// 解析指定 commit 的完整树条目（mode + blob oid + path）。
pub(crate) fn list_tree_entries(repo: &Path, oid: &str) -> Result<Vec<TreeFileEntry>> {
    let raw = run_raw(command(repo), repo, &["ls-tree", "-rz", oid])?;
    let mut entries = vec![];
    for row in raw.split_terminator('\0') {
        let (meta, file) = row
            .split_once('\t')
            .ok_or_else(|| failure("目标树记录无效"))?;
        let mut parts = meta.split_whitespace();
        let mode = parts
            .next()
            .ok_or_else(|| failure("目标树缺少 mode"))?
            .to_owned();
        let _kind = parts.next();
        let blob_oid = parts
            .next()
            .ok_or_else(|| failure("目标树缺少对象哈希"))?
            .to_owned();
        entries.push(TreeFileEntry {
            mode,
            oid: blob_oid,
            path: file.to_owned(),
        });
    }
    Ok(entries)
}

/// 探测路径是否位于 Git 仓库中。若不在 Git 仓库中返回 Ok(None)。
pub(crate) fn try_load_repo_ref(path: &Path) -> Result<Option<RepoRef>> {
    let norm = local(path)?;
    let _guard = Chain::open(&norm)?;
    let out = command(&norm)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map_err(|e| Error::from(e).stage("git"))?;
    if !out.status.success() {
        return Ok(None);
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if val != "true" {
        return Ok(None);
    }
    Ok(Some(RepoRef::load(&norm)?))
}

pub(crate) fn worktree_add_no_checkout(
    main: &Path,
    dst: &Path,
    oid: &str,
    branch: Option<&str>,
    new_branch: Option<&str>,
) -> Result<()> {
    let mut args = vec!["worktree", "add", "--no-checkout"];
    if let Some(b) = new_branch {
        args.extend(["-b", b]);
    } else if branch.is_none() {
        args.push("--detach");
    }
    args.extend([
        "--",
        dst.to_str().ok_or_else(|| unsafe_path("路径编码异常"))?,
        branch.unwrap_or(oid),
    ]);
    git(main, &args)?;
    // git worktree add --no-checkout 不会将 HEAD 树加载到新工作树 Index；
    // 必须显式 read-tree HEAD，确保后续 checkout-index -a 能检出所有缺失跟踪文件且 git status 语义正确。
    git(dst, &["read-tree", "HEAD"])?;
    Ok(())
}

/// 仅检出 Index 中除 `already_placed` 之外的其余跟踪文件（不覆盖已通过 COW 落盘的等价大文件）。
/// 通过单次 `git checkout-index --stdin -z` 精确检出缺失集合，任何检出失败都会返回明确错误。
pub(crate) fn checkout_index_missing(dst: &Path, already_placed: &[String]) -> Result<()> {
    use std::io::Write;
    use std::process::Stdio;
    let skip: std::collections::HashSet<String> = already_placed
        .iter()
        .map(|p| p.replace('\\', "/").to_ascii_lowercase())
        .collect();
    let raw = run_raw(command(dst), dst, &["ls-files", "-z"])?;
    let missing: Vec<&str> = raw
        .split_terminator('\0')
        .filter(|p| !p.is_empty() && !skip.contains(&p.to_ascii_lowercase()))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut cmd = command(dst);
    cmd.args(["checkout-index", "--stdin", "-z"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| Error::from(e).stage("git"))?;
    if let Some(mut stdin) = child.stdin.take() {
        for p in missing {
            stdin
                .write_all(p.as_bytes())
                .and_then(|_| stdin.write_all(&[0]))
                .map_err(|e| Error::from(e).stage("git"))?;
        }
    }
    let out = child
        .wait_with_output()
        .map_err(|e| Error::from(e).stage("git"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(failure(format!("git checkout-index 失败：{stderr}")).at(dst));
    }
    Ok(())
}

/// 刷新 Index 中 stat 缓存，确保 COW 落盘文件不会触发后续无谓全量重读。
pub(crate) fn refresh_index(dst: &Path) -> Result<()> {
    let _ = command(dst)
        .args(["update-index", "-q", "--refresh"])
        .output();
    Ok(())
}

// status 在时间戳变化时也可能启动 clean/process。预检按原始内容保守判断，
// 不进入子模块执行其自己的过滤器。正式检出和检出后的校验保留 Git 转换。
pub(crate) fn preflight_status(repo: &Path) -> Result<WorktreeStatus> {
    let cmd = command_without_filters(repo)?;
    let raw = run_raw(
        cmd,
        repo,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=all",
            "--ignore-submodules=dirty",
        ],
    )?;
    Ok(parse_porcelain_status(&raw))
}

pub(crate) fn preflight_dirty(repo: &Path) -> Result<bool> {
    let st = preflight_status(repo)?;
    Ok(!st.tracked_modified.is_empty() || !st.untracked.is_empty())
}

/// 检查指定提交是否被至少一个持久 Git 引用（分支、标签、远程跟踪引用）可达。
/// 严禁把 reflog 视为持久保护。
pub(crate) fn commit_saved_by_persistent_ref(repo: &Path, oid: &str) -> Result<bool> {
    if oid.len() < 7
        || oid.len() > 64
        || !oid.bytes().all(|b| b.is_ascii_hexdigit())
        || oid.bytes().all(|b| b == b'0')
    {
        return Err(invalid("无效的提交哈希"));
    }
    let full_oid = resolve(repo, oid)?;
    let refs = git(
        repo,
        &[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "--contains",
            &full_oid,
            "refs/heads",
            "refs/tags",
            "refs/remotes",
        ],
    )?;
    Ok(!refs.trim().is_empty())
}
fn dirty(repo: &Path) -> Result<bool> {
    Ok(!git(
        repo,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    )?
    .is_empty())
}
pub(crate) struct RepoRef {
    pub path: PathBuf,
    pub main: PathBuf,
    pub common: PathBuf,
    pub key: String,
    pub _pins: Vec<Chain>,
}
impl RepoRef {
    pub fn load(repo: &Path) -> Result<Self> {
        let path = top(repo)?;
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
        Ok(Self {
            path,
            main,
            common,
            key,
            _pins: pins,
        })
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorktreeEntry {
    pub path: PathBuf,
    pub head: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub locked: bool,
    pub lock_reason: Option<String>,
    pub prunable: bool,
    pub prune_reason: Option<String>,
}
pub(crate) fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeEntry>> {
    let raw = git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    Ok(parse_worktree_porcelain(&raw))
}
fn parse_worktree_porcelain(raw: &str) -> Vec<WorktreeEntry> {
    let mut entries = vec![];
    let mut current: Option<WorktreeEntry> = None;
    for token in raw.split('\0') {
        if token.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(p) = token.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            let path = local(Path::new(p)).unwrap_or_else(|_| PathBuf::from(p));
            current = Some(WorktreeEntry {
                path,
                ..WorktreeEntry::default()
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        if let Some(oid) = token.strip_prefix("HEAD ") {
            entry.head = Some(oid.to_owned());
        } else if let Some(b) = token.strip_prefix("branch ") {
            entry.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_owned());
        } else if token == "detached" {
            entry.detached = true;
        } else if token == "bare" {
            entry.bare = true;
        } else if token == "locked" {
            entry.locked = true;
        } else if let Some(reason) = token.strip_prefix("locked ") {
            entry.locked = true;
            entry.lock_reason = Some(reason.to_owned());
        } else if token == "prunable" {
            entry.prunable = true;
        } else if let Some(reason) = token.strip_prefix("prunable ") {
            entry.prunable = true;
            entry.prune_reason = Some(reason.to_owned());
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorktreeRemoveMode {
    /// 非 force 安全删除：仅传 `git worktree remove -- <path>`，保留 Git 原生数据保护。
    Safe,
    /// 强制删除：`git worktree remove --force -- <path>`。
    Force,
    /// 强制删除已锁定工作树：`git worktree remove --force --force -- <path>`。
    ForceLocked,
}

pub(crate) fn worktree_remove(main: &Path, dst: &Path, mode: WorktreeRemoveMode) -> Result<()> {
    let target = dst.to_str().ok_or_else(|| unsafe_path("路径编码异常"))?;
    let mut args = vec!["worktree", "remove"];
    match mode {
        WorktreeRemoveMode::Safe => {}
        WorktreeRemoveMode::Force => args.push("--force"),
        WorktreeRemoveMode::ForceLocked => args.extend(["--force", "--force"]),
    }
    args.extend(["--", target]);
    git(main, &args)?;
    Ok(())
}

pub(crate) fn worktree_prune_preview(main: &Path) -> Result<Vec<String>> {
    run_combined_lines(
        command(main),
        main,
        &[
            "worktree",
            "prune",
            "--dry-run",
            "--verbose",
            "--expire",
            "now",
        ],
    )
}

pub(crate) fn worktree_prune(main: &Path) -> Result<Vec<String>> {
    run_combined_lines(
        command(main),
        main,
        &["worktree", "prune", "--verbose", "--expire", "now"],
    )
}
pub(crate) fn branch_head(main: &Path, branch: &str) -> Result<Option<String>> {
    validate_branch_name(main, branch)?;
    let refs = git(
        main,
        &[
            "for-each-ref",
            "--format=%(refname)\t%(objectname)",
            "refs/heads",
        ],
    )?;
    let full = format!("refs/heads/{branch}");
    for line in refs.lines() {
        if let Some((name, oid)) = line.split_once('\t')
            && name.eq_ignore_ascii_case(&full)
        {
            return Ok(Some(oid.to_owned()));
        }
    }
    Ok(None)
}
pub(crate) fn delete_branch(main: &Path, branch: &str, force: bool) -> Result<()> {
    validate_branch_name(main, branch)?;
    let flag = if force { "-D" } else { "-d" };
    git(main, &["branch", flag, "--", branch])?;
    Ok(())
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
        let info = RepoRef::load(&opts.repo)?;
        let path = info.path;
        let main = info.main;
        let common = info.common;
        let key = info.key;
        let pins = info._pins;
        if opts.branch.is_some() && opts.new_branch.is_some() {
            return Err(invalid("不能同时使用已有和新建分支"));
        }
        if let Some(b) = opts.branch.as_ref().or(opts.new_branch.as_ref()) {
            validate_branch_name(&path, b)?;
            let exists = branch_head(&path, b)?.is_some();
            if exists != opts.branch.is_some() {
                return Err(failure("已有分支不存在或新分支名称已被使用"));
            }
            if list_worktrees(&path)?.iter().any(|w| {
                w.branch
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(b))
            }) {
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

#[test]
fn porcelain_status_classifies_tracked_renames_untracked_and_ignored() {
    let raw = " M src/lib.rs\0R  new.rs\0old.rs\0?? untracked/a.txt\0!! .env\0!! target/\0";
    let st = parse_porcelain_status(raw);
    assert_eq!(st.tracked_modified, vec!["src/lib.rs", "new.rs"]);
    assert_eq!(st.untracked, vec!["untracked/a.txt"]);
    assert_eq!(st.ignored, vec![".env", "target/"]);
}

#[test]
fn detailed_status_distinguishes_conflicts_staged_unstaged_and_deletions() {
    let raw = "UU conflict.txt\0M  staged.rs\0D  staged_gone.rs\0R  renamed_new.rs\0renamed_old.rs\0 M dirty.rs\0 D gone.rs\0MM both.rs\0?? new.txt\0!! build/\0";
    let st = parse_detailed_status(raw);
    assert_eq!(st.conflicted, vec!["conflict.txt"]);
    assert_eq!(st.staged, vec!["staged.rs", "renamed_new.rs", "both.rs"]);
    assert_eq!(st.staged_deleted, vec!["staged_gone.rs", "renamed_old.rs"]);
    assert_eq!(st.unstaged_modified, vec!["dirty.rs", "both.rs"]);
    assert_eq!(st.unstaged_deleted, vec!["gone.rs"]);
    assert_eq!(st.untracked, vec!["new.txt"]);
    assert_eq!(st.ignored, vec!["build/"]);
    assert!(st.has_conflicts());
    assert!(st.has_staged());
}

#[test]
fn git_attrs_verbatim_requires_no_transforms() {
    let clean = FileGitAttrs::default();
    assert!(clean.is_binary_verbatim(false));
    assert!(!clean.is_binary_verbatim(true));

    let binary = FileGitAttrs {
        text: Some("unset".into()),
        ..FileGitAttrs::default()
    };
    assert!(binary.is_binary_verbatim(true));
    assert!(binary.is_binary_verbatim(false));

    let lfs = FileGitAttrs {
        filter: Some("lfs".into()),
        text: Some("unset".into()),
        ..FileGitAttrs::default()
    };
    assert!(!lfs.is_binary_verbatim(false));

    let with_eol = FileGitAttrs {
        eol: Some("lf".into()),
        ..FileGitAttrs::default()
    };
    assert!(!with_eol.is_binary_verbatim(false));
}

#[test]
fn worktree_no_checkout_read_tree_and_checkout_missing_restores_all_files_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let wt = tmp.path().join("wt");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]).unwrap();
    git(&repo, &["config", "core.autocrlf", "false"]).unwrap();
    git(&repo, &["config", "user.name", "test"]).unwrap();
    git(&repo, &["config", "user.email", "test@example.com"]).unwrap();
    std::fs::write(repo.join("small.rs"), b"fn main() {}\n").unwrap();
    std::fs::write(repo.join("large.bin"), vec![0x5Au8; 8192]).unwrap();
    git(&repo, &["add", "."]).unwrap();
    git(&repo, &["commit", "-m", "init"]).unwrap();
    let oid = resolve(&repo, "HEAD").unwrap();

    worktree_add_no_checkout(&repo, &wt, &oid, None, None).unwrap();
    // 模拟已通过 COW 落盘的大文件
    std::fs::write(wt.join("large.bin"), vec![0x5Au8; 8192]).unwrap();
    checkout_index_missing(&wt, &["large.bin".to_owned()]).unwrap();
    refresh_index(&wt).unwrap();

    assert_eq!(
        std::fs::read(wt.join("small.rs")).unwrap(),
        b"fn main() {}\n"
    );
    assert_eq!(
        std::fs::read(wt.join("large.bin")).unwrap(),
        vec![0x5Au8; 8192]
    );
    assert!(!dirty(&wt).unwrap());

    let _ = worktree_remove(&repo, &wt, WorktreeRemoveMode::Force);
}
