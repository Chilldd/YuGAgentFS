use serde_json::Value;
use std::{fs, path::Path, process::Command};
use yugfs_core::{Engine, volume};
fn git(p: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(p)
        .env_clear()
        .envs(
            std::env::vars_os()
                .filter(|(k, _)| !k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_")),
        )
        .env("GIT_CONFIG_GLOBAL", "NUL")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@localhost",
            "-c",
            "core.hooksPath=NUL",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}
fn cli(p: &Path, args: &[&str], success: bool) -> Value {
    let r = Command::new(env!("CARGO_BIN_EXE_yugfs"))
        .current_dir(p)
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&r.stdout).unwrap();
    assert_eq!(r.status.success(), success, "{args:?} {v}");
    assert_eq!(v["success"], success);
    v
}
#[test]
fn ntfs_refused() {
    let t = tempfile::tempdir().unwrap();
    if Engine::new().inspect_volume(t.path()).unwrap().file_system == "NTFS" {
        assert!(cli(t.path(), &["init"], false)["error"].is_object());
        assert_eq!(t.path().read_dir().unwrap().count(), 0);
        // 新子命令参数校验与顶层帮助契约
        let help = cli(t.path(), &["unknown-cmd"], false);
        assert_eq!(help["error"]["code"], "INVALID_ARGUMENT");
        let msg = help["error"]["message"].as_str().unwrap();
        assert!(msg.contains("init") && msg.contains("workspace") && msg.contains("baseline"));
        assert_eq!(
            cli(t.path(), &["workspace", "info"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["workspace", "info", "-h"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        let bad_create = cli(t.path(), &["workspace", "create", "--unknown"], false);
        assert_eq!(bad_create["error"]["code"], "INVALID_ARGUMENT");
        assert!(
            bad_create["error"]["message"]
                .as_str()
                .unwrap()
                .contains("--baseline")
        );
        assert_eq!(
            cli(t.path(), &["baseline", "info"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["baseline", "info", "-h"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["baseline", "remove"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["baseline", "prune", "--keep", "abc"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["baseline", "list", "--all"], false)["error"]["code"],
            "CLONE_UNSUPPORTED"
        );
        assert_eq!(
            cli(t.path(), &["baseline", "prune", "--all"], false)["error"]["code"],
            "CLONE_UNSUPPORTED"
        );
        assert_eq!(
            cli(t.path(), &["workspace", "remove"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["workspace", "list", "--unknown"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["workspace", "list", "--all"], false)["error"]["code"],
            "CLONE_UNSUPPORTED"
        );
        assert_eq!(
            cli(t.path(), &["workspace", "recover", "--all"], false)["error"]["code"],
            "CLONE_UNSUPPORTED"
        );
    }
}

#[test]
#[ignore = "仅限明确授权创建测试提交、分支及 Worktree 的专用 ReFS 镜像"]
fn real_workspace() {
    let id = std::env::var("YUGFS_TEST_ID").unwrap();
    let v = volume::info(&id).unwrap();
    assert!(v.managed && v.mounted && v.mounts.len() == 1);
    assert_eq!(
        v.virtual_disk_id.unwrap(),
        std::env::var("YUGFS_DETACH_VIRTUAL_ID").unwrap()
    );
    let root = Path::new(&v.mounts[0]);
    assert_eq!(
        Engine::new().inspect_volume(root).unwrap().volume,
        v.volume_guid
    );
    let lab = root.join(yugfs_core::operation_id());
    fs::create_dir(&lab).unwrap();
    let repo = lab.join("项目");
    let p = &repo;
    fs::create_dir(p).unwrap();
    git(p, &["init", "-q", "-b", "main"]);
    assert_eq!(
        fs::canonicalize(git(p, &["rev-parse", "--show-toplevel"])).unwrap(),
        fs::canonicalize(p).unwrap()
    );
    // 产品使用宿主 Git 配置，夹具命令隔离全局配置。局部固定换行以便交叉核对。
    git(p, &["config", "--local", "core.autocrlf", "false"]);
    for (file, data) in [
        ("Cargo.toml", "[package]\nname='fixture'\nversion='1.0.0'"),
        ("Cargo.lock", "# lock"),
        ("app.csproj", "<Project/>"),
        ("package.json", r#"{"dependencies":{"vite":"6"}}"#),
        ("package-lock.json", "{}"),
        (".gitignore", "/target/\n/node_modules/"),
        (
            ".yug-workspace.toml",
            "version=1\n[[task]]\nid='build'\nroot='.'\ncommand=['cargo','build']\ninherit=['target']\nrequired=true",
        ),
        ("file", "first"),
    ] {
        fs::write(p.join(file), data).unwrap()
    }
    git(p, &["add", "."]);
    git(p, &["commit", "-qm", "test: 初始化混合项目"]);
    git(p, &["branch", "feature"]);
    fs::create_dir(p.join("target")).unwrap();
    fs::write(p.join("target/cache"), [22; 8193]).unwrap();
    fs::write(p.join("target/.cargo-lock"), []).unwrap();
    let create = ["workspace", "create"];
    let before = git(p, &["worktree", "list", "--porcelain"]);
    let preview = cli(p, &["workspace", "create", "--dry-run"], true);
    assert_eq!(preview["data"]["projects"].as_array().unwrap().len(), 3);
    assert!(!Path::new(preview["data"]["path"].as_str().unwrap()).exists());
    assert_eq!(before, git(p, &["worktree", "list", "--porcelain"]));
    let ws = cli(p, &create, true);
    let dir = Path::new(ws["data"]["path"].as_str().unwrap());
    let ws_id = ws["data"]["workspaceId"].as_str().unwrap();
    assert_eq!(git(dir, &["branch", "--show-current"]), "");
    let listed = cli(p, &["workspace", "list"], true);
    assert!(
        listed["data"]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["workspaceId"] == ws_id && w["status"] == "ready")
    );
    let info = cli(p, &["workspace", "info", ws_id], true);
    assert_eq!(info["data"]["status"], "ready");
    assert_eq!(info["data"]["dirty"], false);
    let linked = cli(dir, &["workspace", "create", "--dry-run"], true);
    assert_eq!(linked["data"]["project"], ws["data"]["project"]);
    assert_eq!(linked["data"]["management"]["needsInit"], false);
    let temp = tempfile::tempdir_in(std::env::var_os("YUGFS_HOME").unwrap()).unwrap();
    let reg = temp.path();
    let filename = format!("{id}.json");
    fs::copy(
        Path::new(&std::env::var_os("YUGFS_HOME").unwrap()).join(&filename),
        reg.join(filename),
    )
    .unwrap();
    let custom = lab.join("自定义管理根");
    let nested = dir.join("nested");
    let rejected = Command::new(env!("CARGO_BIN_EXE_yugfs"))
        .current_dir(p)
        .env("YUGFS_HOME", reg)
        .args(["init", "--root"])
        .arg(&nested)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&rejected.stdout).unwrap()["error"]["code"],
        "PATH_UNSAFE"
    );
    assert!(!nested.exists());
    for dry in [true, false] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_yugfs"));
        command
            .current_dir(p)
            .env("YUGFS_HOME", reg)
            .args(["init", "--root"])
            .arg(&custom)
            .arg("--json");
        if dry {
            command.arg("--dry-run");
        }
        if !dry {
            let mut children: Vec<_> = (0..4)
                .map(|_| {
                    command
                        .stdout(std::process::Stdio::piped())
                        .spawn()
                        .unwrap()
                })
                .collect();
            for process in children.drain(..) {
                let r = process.wait_with_output().unwrap();
                assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stdout));
            }
        }
        let r = command.output().unwrap();
        assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stdout));
        assert_eq!(custom.exists(), !dry);
    }
    cli(p, &["init"], true);
    cli(
        p,
        &["init", "--root", lab.join("other").to_str().unwrap()],
        false,
    );
    let args = [
        "workspace",
        "create",
        "--mode",
        "lightweight",
        "--source",
        ".",
        "--source-stable",
        "--trust-config",
        "--task",
        "build",
        "--new-branch",
        "work",
    ];
    let v = cli(p, &args, true);
    let target = Path::new(v["data"]["path"].as_str().unwrap());
    assert_eq!(v["data"]["transfers"][0]["actual"]["clonedBytes"], 8192);
    assert_eq!(git(target, &["branch", "--show-current"]), "work");
    assert!(!target.join("target/.cargo-lock").exists());
    fs::write(target.join("target/cache"), "changed").unwrap();
    assert_eq!(fs::read(p.join("target/cache")).unwrap(), [22; 8193]);
    fs::create_dir(p.join("node_modules")).unwrap();
    fs::write(p.join("node_modules/tiny"), "abc").unwrap();
    for excluded in [".vite", ".CACHE"] {
        let folder = p.join("node_modules").join(excluded);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("runtime"), [0; 8192]).unwrap();
    }
    let auto = [
        "workspace",
        "create",
        "--mode",
        "auto",
        "--source",
        ".",
        "--source-stable",
        "--task",
        ".:npm",
    ];
    let fallback = cli(p, &auto, true);
    assert_eq!(fallback["data"]["actualMode"], "standard");
    assert_eq!(fallback["data"]["nextActions"].as_array().unwrap().len(), 1);
    let copied = cli(p, &[&auto[..], &["--allow-copy"]].concat(), true);
    assert_eq!(copied["data"]["actualMode"], "cached-copy");
    assert_eq!(copied["data"]["transfers"][0]["actual"]["writtenBytes"], 3);
    let copied_path = Path::new(copied["data"]["path"].as_str().unwrap());
    assert!(!copied_path.join("node_modules/.vite").exists());
    assert!(!copied_path.join("node_modules/.cache").exists());
    assert_eq!(copied["data"]["preparationRequired"], true);
    assert_eq!(copied["data"]["nextActions"][0]["kind"], "manual");
    assert!(copied["data"]["nextActions"][0].get("command").is_none());
    assert_eq!(
        fallback["data"]["nextActions"][0]["command"],
        serde_json::json!(["npm", "ci"])
    );
    partial_cancellation(p);
    let rec_preview = cli(p, &["workspace", "recover", "--dry-run"], true);
    assert!(rec_preview["data"]["recovered"].as_u64().unwrap() >= 1);
    let rec_run = cli(p, &["workspace", "recover"], true);
    assert!(rec_run["data"]["recovered"].as_u64().unwrap() >= 1);
    // Cargo 可为同一 rlib 生成两个名称。未知硬链接不能自动拆分或降级。
    let before = git(p, &["worktree", "list", "--porcelain"]);
    let alias = p.join("target/alias.rlib");
    fs::hard_link(p.join("target/cache"), &alias).unwrap();
    let blocked = cli(p, &args[..args.len() - 2], false);
    assert_eq!(blocked["error"]["code"], "UNSUPPORTED_FILE");
    assert_eq!(before, git(p, &["worktree", "list", "--porcelain"]));
    fs::remove_file(alias).unwrap();
    fs::write(p.join("node_modules/.env.local"), "sentinel").unwrap();
    assert_eq!(cli(p, &auto, false)["error"]["code"], "PATH_UNSAFE");
    fs::remove_file(p.join("node_modules/.env.local")).unwrap();
    cli(p, &["workspace", "create", "--branch", "work"], false);
    let rm_dry = cli(
        p,
        &[
            "workspace",
            "remove",
            v["data"]["workspaceId"].as_str().unwrap(),
            "--delete-branch",
            "--dry-run",
        ],
        true,
    );
    assert_eq!(rm_dry["data"]["branchDeleted"], "work");
    let rm_run = cli(
        p,
        &[
            "workspace",
            "remove",
            v["data"]["workspaceId"].as_str().unwrap(),
            "--delete-branch",
        ],
        true,
    );
    assert_eq!(rm_run["data"]["directoryRemoved"], true);
    assert_eq!(rm_run["data"]["recordRemoved"], true);
    assert_eq!(rm_run["data"]["branchDeleted"], "work");
    assert!(!target.exists());
    let bl_create = cli(
        p,
        &[
            "baseline",
            "create",
            "--name",
            "base1",
            "--mode",
            "lightweight",
            "--task",
            "build",
            "--source",
            ".",
            "--source-stable",
            "--trust-config",
        ],
        true,
    );
    let bl_id = bl_create["data"]["baselineId"].as_str().unwrap();
    assert_eq!(bl_create["data"]["ready"], true);
    assert_eq!(
        bl_create["data"]["transfers"][0]["actual"]["clonedBytes"],
        8192
    );
    let bl_list = cli(p, &["baseline", "list"], true);
    assert!(
        bl_list["data"]["baselines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["baselineId"] == bl_id && b["status"] == "ready")
    );
    assert_eq!(
        cli(p, &["baseline", "info", "base1"], true)["data"]["status"],
        "ready"
    );
    let from_bl = cli(
        p,
        &[
            "workspace",
            "create",
            "--mode",
            "lightweight",
            "--task",
            "build",
            "--trust-config",
        ],
        true,
    );
    assert_eq!(from_bl["data"]["baselineId"], bl_id);
    assert_eq!(
        from_bl["data"]["transfers"][0]["actual"]["clonedBytes"],
        8192
    );
    cli(
        p,
        &[
            "workspace",
            "remove",
            from_bl["data"]["workspaceId"].as_str().unwrap(),
        ],
        true,
    );
    assert_eq!(
        cli(p, &["baseline", "remove", bl_id], true)["data"]["recordRemoved"],
        true
    );
    let out = lab.join("自定义");
    cli(
        p,
        &[
            "workspace",
            "create",
            "--branch",
            "feature",
            "--path",
            out.to_str().unwrap(),
        ],
        true,
    );
    assert_eq!(git(&out, &["branch", "--show-current"]), "feature");
    fs::write(p.join("file"), "dirty").unwrap();
    let dirty = cli(p, &create, true);
    assert!(!dirty["warnings"].as_array().unwrap().is_empty());
    assert_eq!(
        fs::read(Path::new(dirty["data"]["path"].as_str().unwrap()).join("file")).unwrap(),
        b"first"
    );
    git(p, &["add", "file"]);
    git(p, &["commit", "-qm", "test: 切换版本"]);
    let before = git(p, &["worktree", "list", "--porcelain"]);
    let custom = lab.join("管理根");
    let init = cli(
        p,
        &["init", "--root", custom.to_str().unwrap(), "--dry-run"],
        false,
    );
    assert_eq!(init["error"]["code"], "PATH_UNSAFE");
    cli(
        p,
        &[
            "workspace",
            "create",
            "--from",
            "HEAD~1",
            "--source",
            ".",
            "--source-stable",
            "--mode",
            "lightweight",
            "--task",
            ".:cargo",
        ],
        false,
    );
    assert_eq!(before, git(p, &["worktree", "list", "--porcelain"]));
    git(p, &["add", "-f", "target/cache"]);
    git(p, &["commit", "-qm", "test: 受控路径冲突"]);
    let before = git(p, &["worktree", "list", "--porcelain"]);
    let blocked = cli(
        p,
        &[
            "workspace",
            "create",
            "--mode",
            "lightweight",
            "--source",
            ".",
            "--source-stable",
            "--task",
            ".:cargo",
        ],
        false,
    );
    assert_eq!(blocked["error"]["code"], "PATH_CONFLICT", "{blocked}");
    assert_eq!(before, git(p, &["worktree", "list", "--porcelain"]));
    for (dir, file) in [
        ("native", "nsh.json"),
        ("web", "package.json"),
        ("legacy", "package.json"),
    ] {
        fs::create_dir(p.join(dir)).unwrap();
        fs::write(p.join(dir).join(file), "{}").unwrap();
    }
    for (name, data) in [
        ("nolock", r#"{"packageManager":"npm@10"}"#),
        ("unknown", "{}"),
        ("conflict", r#"{"packageManager":"pnpm@10"}"#),
    ] {
        fs::create_dir(p.join(name)).unwrap();
        fs::write(p.join(name).join("package.json"), data).unwrap();
    }
    fs::write(p.join("conflict/package-lock.json"), "{}").unwrap();
    git(p, &["add", "nolock", "unknown", "conflict"]);
    fs::write(p.join("web/pnpm-lock.yaml"), "").unwrap();
    fs::write(p.join("legacy/yarn.lock"), "").unwrap();
    git(p, &["add", "native", "web", "legacy"]);
    git(p, &["commit", "-qm", "test: 嵌套项目和多包管理器"]);
    let preview = cli(p, &["workspace", "create", "--dry-run"], true);
    for name in ["nolock", "unknown", "conflict"] {
        let action = preview["data"]["nextActions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["directory"] == name)
            .unwrap();
        assert_eq!(action["kind"], "manual");
        assert!(action.get("command").is_none());
    }
    let projects = preview["data"]["projects"].as_array().unwrap();
    for expected in ["nsh", "pnpm", "yarn", "cargo", "npm", "dotnet"] {
        assert!(projects.iter().any(|pr| pr["kind"] == expected));
    }
    let past = cli(
        p,
        &["workspace", "create", "--from", "HEAD~1", "--dry-run"],
        true,
    );
    assert_eq!(past["data"]["projects"].as_array().unwrap().len(), 3);
    let cross = tempfile::tempdir().unwrap();
    let denied = cross.path().join("denied");
    let before = git(p, &["worktree", "list", "--porcelain"]);
    let err = cli(
        p,
        &["workspace", "create", "--path", denied.to_str().unwrap()],
        false,
    );
    assert_eq!(err["error"]["code"], "VOLUME_MISMATCH");
    assert!(!denied.exists());
    assert_eq!(before, git(p, &["worktree", "list", "--porcelain"]));
    checkout_filter(p);
}

fn partial_cancellation(repo: &Path) {
    use std::sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    };
    use yugfs_core::{
        CancelToken,
        workspace::{Mode, Options},
    };
    static CANCEL: OnceLock<CancelToken> = OnceLock::new();
    static VALIDATED: AtomicUsize = AtomicUsize::new(0);
    let options = Options {
        repo: repo.into(),
        source: Some(repo.into()),
        source_stable: true,
        mode: Mode::CachedCopy,
        tasks: vec![".:cargo".into(), ".:npm".into()],
        progress: Some(|progress| {
            if progress.stage == "validate" && VALIDATED.fetch_add(1, Ordering::SeqCst) == 1 {
                CANCEL.get().unwrap().cancel();
            }
        }),
        ..Options::default()
    };
    CANCEL.set(options.cancel.clone()).unwrap();
    let error = Engine::new().create_workspace(&options).unwrap_err();
    assert_eq!(error.exit_code(), 130, "{error}");
    let data = error.data.unwrap();
    let ws = &data["workspace"];
    assert_eq!(ws["workspaceCreated"], true);
    assert_eq!(ws["sourceReady"], true);
    assert_eq!(ws["cacheComplete"], false);
    assert_eq!(ws["preparationRequired"], true);
    assert_eq!(ws["transfers"][0]["plan"]["published"], true);
    assert!(ws["transfers"][1]["actual"].is_null());
    let dst = Path::new(ws["path"].as_str().unwrap());
    assert!(dst.join("target/cache").exists());
    assert!(!dst.join("node_modules").exists());
    assert_eq!(
        git(dst, &["rev-parse", "HEAD"]),
        git(repo, &["rev-parse", "HEAD"])
    );
    assert!(git(dst, &["status", "--porcelain"]).is_empty());
}

fn checkout_filter(p: &Path) {
    // 仅在隔离仓库配置可逆的本地文本转换，不访问网络。
    git(
        p,
        &[
            "config",
            "--local",
            "filter.fixture.smudge",
            "sed s/plain/rendered/g",
        ],
    );
    git(
        p,
        &[
            "config",
            "--local",
            "filter.fixture.clean",
            "sed s/rendered/plain/g",
        ],
    );
    fs::write(p.join(".gitattributes"), "filtered.txt filter=fixture\n").unwrap();
    fs::write(p.join("filtered.txt"), "plain\n").unwrap();
    git(p, &["add", ".gitattributes", "filtered.txt"]);
    git(p, &["commit", "-qm", "test: 检出过滤器"]);
    git(
        p,
        &[
            "config",
            "--local",
            "filter.fixture.clean",
            "tee .git/preview-probe",
        ],
    );
    fs::write(p.join("filtered.txt"), "dirty\n").unwrap();
    let before = git(p, &["worktree", "list", "--porcelain"]);
    cli(p, &["workspace", "create", "--dry-run"], true);
    assert_eq!(before, git(p, &["worktree", "list", "--porcelain"]));
    assert!(!p.join(".git/preview-probe").exists());
    git(
        p,
        &[
            "config",
            "--local",
            "filter.fixture.clean",
            "sed s/rendered/plain/g",
        ],
    );
    fs::write(p.join("filtered.txt"), "plain\n").unwrap();
    let ws = cli(p, &["workspace", "create"], true);
    let dst = Path::new(ws["data"]["path"].as_str().unwrap());
    assert_eq!(fs::read(dst.join("filtered.txt")).unwrap(), b"rendered\n");
    assert_eq!(fs::read(p.join("filtered.txt")).unwrap(), b"plain\n");
    assert!(git(dst, &["status", "--porcelain"]).is_empty());
}

#[test]
#[ignore = "仅限明确授权的专用 ReFS 镜像，验证 Baseline、删除隔离、pnpm 恢复与完整配置"]
fn real_m3_and_enhancements() {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx},
        System::IO::OVERLAPPED,
    };

    let key = std::env::var("YUGFS_TEST_ID").expect("需指定隔离测试卷");
    let expected_virtual = std::env::var("YUGFS_DETACH_VIRTUAL_ID").expect("需核对虚拟磁盘身份");
    let vol = yugfs_core::volume::info(&key).unwrap();
    assert!(vol.managed && vol.mounted && vol.mounts.len() == 1);
    assert_eq!(
        vol.virtual_disk_id.as_deref(),
        Some(expected_virtual.as_str())
    );

    let mount = PathBuf::from(&vol.mounts[0]);
    let lab = tempfile::tempdir_in(&mount).unwrap();
    let repo = lab.path().join("full-repo");
    fs::create_dir(&repo).unwrap();

    // 1. 构造含完整 .yug-workspace.toml、Cargo 自定义 --target-dir、pnpm 及 P2 技术栈的仓库
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "M3"]);
    git(&repo, &["config", "user.email", "m3@example.com"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    fs::write(
        repo.join(".gitignore"),
        "custom-target/\nnode_modules/\napps/*/node_modules/\n",
    )
    .unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    fs::write(repo.join("Cargo.lock"), "version = 3\n").unwrap();
    fs::write(
        repo.join("package.json"),
        r#"{"name":"root","packageManager":"pnpm@10.27.0"}"#,
    )
    .unwrap();
    fs::write(repo.join("pnpm-lock.yaml"), "lockfileVersion: '9.0'\n").unwrap();
    fs::write(
        repo.join("pnpm-workspace.yaml"),
        "packages:\n  - 'apps/*'\n",
    )
    .unwrap();
    fs::create_dir_all(repo.join("apps/ui")).unwrap();
    fs::write(repo.join("apps/ui/package.json"), r#"{"name":"ui"}"#).unwrap();
    fs::write(repo.join("apps/ui/index.js"), "module.exports = 'ui';\n").unwrap();
    for (dir, file, body) in [
        ("svc-maven", "pom.xml", "<project/>"),
        ("svc-gradle", "build.gradle.kts", ""),
        ("svc-py", "pyproject.toml", "[project]\nname='py'\n"),
        (
            "svc-cpp",
            "CMakeLists.txt",
            "cmake_minimum_required(VERSION 3.20)\n",
        ),
        ("svc-go", "go.mod", "module demo\n"),
    ] {
        fs::create_dir_all(repo.join(dir)).unwrap();
        fs::write(repo.join(dir).join(file), body).unwrap();
    }
    fs::write(
        repo.join(".yug-workspace.toml"),
        r#"version = 1
[workspace]
tasks = ["rust-custom"]

[exclude]
paths = ["**/logs/**"]

[[task]]
id = "rust-custom"
root = "."
command = ["cargo", "build", "--target-dir", "custom-target"]
inherit = ["custom-target"]
required = true
compatibility = ["platform", "lock_graph"]
activity = ["managed_writer", "cargo_profile_lock"]

[[task]]
id = "pnpm-deps"
root = "."
command = ["pnpm", "install"]
inherit = ["node_modules"]
required = true
"#,
    )
    .unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "test: init full stack"]);

    // 准备 Cargo 自定义目录缓存（含被排除的 logs 与真实 profile 子目录 debug/.cargo-lock）
    fs::create_dir_all(repo.join("custom-target/debug/logs")).unwrap();
    fs::write(
        repo.join("custom-target/debug/artifact.bin"),
        vec![0x5Au8; 8193],
    )
    .unwrap();
    fs::write(
        repo.join("custom-target/debug/logs/temp.log"),
        vec![0x11u8; 4096],
    )
    .unwrap();
    fs::write(repo.join("custom-target/debug/.cargo-lock"), b"").unwrap();

    // 验证 P2 技术栈发现
    let preview = cli(&repo, &["workspace", "create", "--dry-run"], true);
    let projects = preview["data"]["projects"].as_array().unwrap();
    for kind in ["cargo", "pnpm", "maven", "gradle", "python", "cmake", "go"] {
        assert!(
            projects.iter().any(|pr| pr["kind"] == kind),
            "缺少技术栈 {kind}: {preview}"
        );
    }

    // 2. 验证真实 profile 子目录活跃 .cargo-lock 探测拦截
    {
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(7)
            .open(repo.join("custom-target/debug/.cargo-lock"))
            .unwrap();
        let mut ov = OVERLAPPED::default();
        unsafe {
            LockFileEx(
                HANDLE(lock_file.as_raw_handle()),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                Some(0),
                1,
                0,
                &mut ov,
            )
            .unwrap();
        }
        let blocked = cli(
            &repo,
            &[
                "baseline",
                "create",
                "--mode",
                "lightweight",
                "--task",
                "rust-custom",
                "--source-stable",
                "--trust-config",
            ],
            false,
        );
        assert_eq!(blocked["error"]["code"], "FILE_IN_USE", "{blocked}");
    }

    // 3. 释放锁后创建受管 Baseline，核对 BuildFacts、排除规则与块克隆
    let bl = cli(
        &repo,
        &[
            "baseline",
            "create",
            "--name",
            "rust-v1",
            "--mode",
            "lightweight",
            "--task",
            "rust-custom",
            "--source-stable",
            "--trust-config",
        ],
        true,
    );
    let bl_id = bl["data"]["baselineId"].as_str().unwrap().to_string();
    assert_eq!(bl["data"]["ready"], true);
    assert_eq!(bl["data"]["actualMode"], "lightweight");
    assert_eq!(
        bl["data"]["entries"][0]["clonedBytes"], 8192,
        "artifact.bin 整簇克隆 8192 B，且 logs 已排除: {bl}"
    );
    assert!(
        bl["data"]["buildFacts"]["rust-custom"]["lockFiles"]["Cargo.lock"]
            .as_str()
            .is_some(),
        "应记录 Cargo.lock BuildFacts: {bl}"
    );
    let bl_path = PathBuf::from(bl["data"]["path"].as_str().unwrap());
    assert!(!bl_path.join("custom-target/debug/logs/temp.log").exists());
    assert!(!bl_path.join("custom-target/debug/.cargo-lock").exists());

    let bl_list = cli(&repo, &["baseline", "list"], true);
    assert!(
        bl_list["data"]["baselines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["baselineId"] == bl_id)
    );
    let bl_info = cli(&repo, &["baseline", "info", &bl_id], true);
    assert_eq!(bl_info["data"]["status"], "ready");

    // 4. 从受管 Baseline 创建工作空间，再测试工作空间 list/info/remove/recover 与删除隔离
    let ws1 = cli(
        &repo,
        &[
            "workspace",
            "create",
            "--name",
            "from-bl",
            "--new-branch",
            "feat/from-bl",
            "--mode",
            "lightweight",
            "--task",
            "rust-custom",
            "--baseline",
            &bl_id,
            "--trust-config",
        ],
        true,
    );
    let ws1_id = ws1["data"]["workspaceId"].as_str().unwrap().to_string();
    let ws1_path = PathBuf::from(ws1["data"]["path"].as_str().unwrap());
    assert_eq!(ws1["data"]["baselineId"], bl_id);
    assert_eq!(ws1["data"]["actualMode"], "lightweight");
    assert_eq!(
        fs::read(ws1_path.join("custom-target/debug/artifact.bin")).unwrap(),
        vec![0x5Au8; 8193]
    );

    // 验证同名目录重建后删除被 PATH_UNSAFE 阻断
    let ws2 = cli(
        &repo,
        &["workspace", "create", "--name", "swap-guard"],
        true,
    );
    let ws2_id = ws2["data"]["workspaceId"].as_str().unwrap().to_string();
    let ws2_path = PathBuf::from(ws2["data"]["path"].as_str().unwrap());
    let backup = lab.path().join("ws2-moved");
    fs::rename(&ws2_path, &backup).unwrap();
    fs::create_dir(&ws2_path).unwrap();
    fs::write(ws2_path.join("sentinel.txt"), "keep-me").unwrap();
    let denied = cli(&repo, &["workspace", "remove", &ws2_id, "--force"], false);
    assert_eq!(denied["error"]["code"], "PATH_UNSAFE", "{denied}");
    assert_eq!(
        fs::read_to_string(ws2_path.join("sentinel.txt")).unwrap(),
        "keep-me"
    );
    fs::remove_dir_all(&ws2_path).unwrap();
    fs::rename(&backup, &ws2_path).unwrap();
    cli(&repo, &["workspace", "remove", &ws2_id], true);
    assert!(!ws2_path.exists());

    // 正常移除 ws1 并删除其分支
    let rm1 = cli(
        &repo,
        &["workspace", "remove", &ws1_id, "--delete-branch"],
        true,
    );
    assert_eq!(rm1["data"]["directoryRemoved"], true);
    assert_eq!(rm1["data"]["branchDeleted"], "feat/from-bl");
    assert!(!ws1_path.exists());

    // 5. 验证 pnpm 内部目录 Junction 重建 + 元数据路径修正
    let pnpm_pkg_target = repo
        .join("node_modules")
        .join(".pnpm")
        .join("pkg@1.0.0")
        .join("node_modules")
        .join("pkg");
    fs::create_dir_all(&pnpm_pkg_target).unwrap();
    fs::write(pnpm_pkg_target.join("index.js"), vec![b'p'; 8192]).unwrap();
    for (link, target) in [
        (repo.join("node_modules").join("pkg"), pnpm_pkg_target),
        (
            repo.join("node_modules").join("ui"),
            repo.join("apps").join("ui"),
        ),
    ] {
        let st = Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                target.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(st.success(), "mklink /J 失败: {link:?} -> {target:?}");
    }
    let repo_str = repo.to_string_lossy().to_string();
    fs::write(
        repo.join("node_modules/.modules.yaml"),
        format!("virtualStoreDir: {repo_str}\\node_modules\\.pnpm\n"),
    )
    .unwrap();
    fs::write(
        repo.join("node_modules/.pnpm-workspace-state-v1.json"),
        serde_json::json!({
            "projects": {
                repo_str.clone(): { "name": "root" },
                repo.join("apps/ui").to_string_lossy().to_string(): { "name": "ui" }
            }
        })
        .to_string(),
    )
    .unwrap();

    let ws_pnpm = cli(
        &repo,
        &[
            "workspace",
            "create",
            "--name",
            "pnpm-check",
            "--mode",
            "lightweight",
            "--task",
            "pnpm-deps",
            "--source",
            ".",
            "--source-stable",
            "--trust-config",
        ],
        true,
    );
    let ws_pnpm_id = ws_pnpm["data"]["workspaceId"].as_str().unwrap().to_string();
    let ws_pnpm_path = PathBuf::from(ws_pnpm["data"]["path"].as_str().unwrap());
    assert_eq!(ws_pnpm["data"]["actualMode"], "lightweight");
    assert_eq!(ws_pnpm["data"]["transfers"][0]["pnpmRestore"], true);
    let pkg_real = fs::canonicalize(ws_pnpm_path.join("node_modules/pkg")).unwrap();
    let ui_real = fs::canonicalize(ws_pnpm_path.join("node_modules/ui")).unwrap();
    let ws_canon = fs::canonicalize(&ws_pnpm_path).unwrap();
    assert!(
        pkg_real.starts_with(&ws_canon),
        "{pkg_real:?} vs {ws_canon:?}"
    );
    assert!(
        ui_real.starts_with(&ws_canon),
        "{ui_real:?} vs {ws_canon:?}"
    );
    assert_eq!(
        fs::read_to_string(ws_pnpm_path.join("node_modules/ui/index.js")).unwrap(),
        "module.exports = 'ui';\n"
    );
    let rebased_yaml = fs::read_to_string(ws_pnpm_path.join("node_modules/.modules.yaml")).unwrap();
    assert!(!rebased_yaml.contains(&repo_str), "{rebased_yaml}");
    let rebased_state =
        fs::read_to_string(ws_pnpm_path.join("node_modules/.pnpm-workspace-state-v1.json"))
            .unwrap();
    assert!(!rebased_state.contains(&repo_str), "{rebased_state}");

    // 6. 验证 pnpm 工作区（含跨目录联接 apps/ui）经过 Baseline 封存与恢复的完整链路
    let bl_pnpm = cli(
        &repo,
        &[
            "baseline",
            "create",
            "--name",
            "pnpm-v1",
            "--mode",
            "lightweight",
            "--task",
            "pnpm-deps",
            "--source-stable",
            "--trust-config",
        ],
        true,
    );
    let bl_pnpm_id = bl_pnpm["data"]["baselineId"].as_str().unwrap().to_string();
    assert_eq!(bl_pnpm["data"]["ready"], true);
    assert!(
        !bl_pnpm["data"]["entries"][0]["workspaceJunctions"]
            .as_array()
            .unwrap()
            .is_empty(),
        "跨目录联接 apps/ui 应保存为 workspaceJunctions: {bl_pnpm}"
    );
    let ws_pnpm_bl = cli(
        &repo,
        &[
            "workspace",
            "create",
            "--name",
            "pnpm-from-bl",
            "--mode",
            "lightweight",
            "--task",
            "pnpm-deps",
            "--baseline",
            &bl_pnpm_id,
            "--trust-config",
        ],
        true,
    );
    let ws_pnpm_bl_id = ws_pnpm_bl["data"]["workspaceId"]
        .as_str()
        .unwrap()
        .to_string();
    let ws_pnpm_bl_path = PathBuf::from(ws_pnpm_bl["data"]["path"].as_str().unwrap());
    let bl_ui_real = fs::canonicalize(ws_pnpm_bl_path.join("node_modules/ui")).unwrap();
    let bl_pkg_real = fs::canonicalize(ws_pnpm_bl_path.join("node_modules/pkg")).unwrap();
    let ws_bl_canon = fs::canonicalize(&ws_pnpm_bl_path).unwrap();
    assert!(
        bl_ui_real.starts_with(&ws_bl_canon),
        "{bl_ui_real:?} vs {ws_bl_canon:?}"
    );
    assert!(
        bl_pkg_real.starts_with(&ws_bl_canon),
        "{bl_pkg_real:?} vs {ws_bl_canon:?}"
    );
    assert_eq!(
        fs::read_to_string(ws_pnpm_bl_path.join("node_modules/ui/index.js")).unwrap(),
        "module.exports = 'ui';\n"
    );

    // 清理测试创建的工作空间与 Baseline
    cli(&repo, &["workspace", "remove", &ws_pnpm_id], true);
    cli(&repo, &["workspace", "remove", &ws_pnpm_bl_id], true);
    let bl_rec = cli(&repo, &["baseline", "recover", "--dry-run"], true);
    assert_eq!(bl_rec["data"]["failed"], 0);
    let bl_rm = cli(&repo, &["baseline", "remove", &bl_id], true);
    assert_eq!(bl_rm["data"]["directoryRemoved"], true);
    let bl_pnpm_rm = cli(&repo, &["baseline", "remove", &bl_pnpm_id], true);
    assert_eq!(bl_pnpm_rm["data"]["directoryRemoved"], true);
    let ws_rec = cli(&repo, &["workspace", "recover", "--dry-run"], true);
    assert_eq!(ws_rec["data"]["failed"], 0);
}
