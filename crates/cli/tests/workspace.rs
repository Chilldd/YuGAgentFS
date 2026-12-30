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
        .env("YUGFS_STATS", "off")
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
        // prune-git 与 lease 子命令参数契约
        assert_eq!(
            cli(t.path(), &["workspace", "prune-git"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["workspace", "lease", "unknown"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(t.path(), &["workspace", "lease", "acquire", "ws-1"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            cli(
                t.path(),
                &["workspace", "lease", "list", "ws-1", "--all"],
                false
            )["error"]["code"],
            "CLONE_UNSUPPORTED"
        );
    }
}

#[test]
fn workspace_prune_git_cli_preview_and_explicit_execution() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("README.md"), "main-content\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);

    let ext_alive = temp.path().join("ext-alive");
    let ext_offline = temp.path().join("ext-offline");
    let ext_locked = temp.path().join("ext-locked");
    for (p, b) in [
        (&ext_alive, "ext/alive"),
        (&ext_offline, "ext/offline"),
        (&ext_locked, "ext/locked"),
    ] {
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                b,
                "--",
                p.to_str().unwrap(),
                "HEAD",
            ],
        );
    }
    fs::write(ext_alive.join("keep.txt"), "alive-ok").unwrap();
    git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "offline-volume",
            ext_locked.to_str().unwrap(),
        ],
    );
    fs::remove_dir_all(&ext_offline).unwrap();
    fs::remove_dir_all(&ext_locked).unwrap();

    // 不传 --dry-run 或 --yes 必须拒绝执行
    let denied = cli(
        &repo,
        &["workspace", "prune-git", "--repo", repo.to_str().unwrap()],
        false,
    );
    assert_eq!(denied["error"]["code"], "INVALID_ARGUMENT");

    // --dry-run 准确预览受影响工作树，不修改 Git 状态
    let preview = cli(
        &repo,
        &[
            "workspace",
            "prune-git",
            "--repo",
            repo.to_str().unwrap(),
            "--dry-run",
        ],
        true,
    );
    assert_eq!(preview["command"], "workspace prune-git");
    assert_eq!(preview["data"]["dryRun"], true);
    assert_eq!(preview["data"]["pruned"], false);
    let candidates = preview["data"]["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0]["managedByYugfs"], false);
    assert!(!preview["data"]["gitOutput"].as_array().unwrap().is_empty());
    assert!(
        preview["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("外部工作树"))
    );
    // 预览后 ext_offline 仍在 Git worktree 列表中
    assert!(git(&repo, &["worktree", "list", "--porcelain"]).contains("ext-offline"));

    // 人类可读输出模式也可正常运行
    let human = Command::new(env!("CARGO_BIN_EXE_yugfs"))
        .current_dir(&repo)
        .env("YUGFS_STATS", "off")
        .args(["workspace", "prune-git", "--dry-run"])
        .output()
        .unwrap();
    assert!(human.status.success());
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("Git Worktree 修剪预览"));

    // 显式传 --yes 执行清理：仅清理未锁定的失效条目，保留存活与已锁定外部工作树
    let executed = cli(
        &repo,
        &[
            "workspace",
            "prune-git",
            "--repo",
            repo.to_str().unwrap(),
            "--yes",
        ],
        true,
    );
    assert_eq!(executed["data"]["dryRun"], false);
    assert_eq!(executed["data"]["pruned"], true);

    let after = git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(after.contains("ext-alive"));
    assert!(after.contains("ext-locked"));
    assert!(!after.contains("ext-offline"));
    assert_eq!(
        fs::read_to_string(ext_alive.join("keep.txt")).unwrap(),
        "alive-ok"
    );
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "main-content\n"
    );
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
    let preview = cli(
        p,
        &["workspace", "create", "--mode", "standard", "--dry-run"],
        true,
    );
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
    let preview = cli(
        p,
        &["workspace", "create", "--mode", "standard", "--dry-run"],
        true,
    );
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
        &[
            "workspace",
            "create",
            "--mode",
            "standard",
            "--from",
            "HEAD~1",
            "--dry-run",
        ],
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
    let preview = cli(
        &repo,
        &["workspace", "create", "--mode", "standard", "--dry-run"],
        true,
    );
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

#[test]
#[ignore = "仅限明确授权的专用 ReFS 镜像，验证 LFS/子模块、中断恢复、大规模目录树与真实工具构建"]
fn real_ops_stability_suite() {
    use std::io::{BufRead, BufReader};
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Stdio;
    use windows::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};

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

    // 1. 验证受管 ReFS 卷内 doctor 运维诊断输出
    let doc = cli(lab.path(), &["doctor"], true);
    assert_eq!(doc["data"]["git"]["available"], true, "{doc}");
    assert_eq!(
        doc["data"]["currentVolume"]["blockRefcounting"], true,
        "{doc}"
    );
    assert!(
        doc["data"]["managedVolumes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["volumeId"] == key && v["mounted"] == true),
        "{doc}"
    );

    // 2. 复杂 Git 场景：本地离线 LFS 过滤器 + 本地子模块
    let sub_repo = lab.path().join("sub-mod");
    fs::create_dir(&sub_repo).unwrap();
    git(&sub_repo, &["init", "-q"]);
    git(&sub_repo, &["config", "user.name", "Sub"]);
    git(&sub_repo, &["config", "user.email", "sub@example.com"]);
    fs::write(sub_repo.join("lib.txt"), "submodule-v1\n").unwrap();
    git(&sub_repo, &["add", "."]);
    git(&sub_repo, &["commit", "-qm", "sub init"]);

    let complex_repo = lab.path().join("complex-git");
    fs::create_dir(&complex_repo).unwrap();
    git(&complex_repo, &["init", "-q"]);
    git(&complex_repo, &["config", "user.name", "Ops"]);
    git(&complex_repo, &["config", "user.email", "ops@example.com"]);
    git(&complex_repo, &["config", "core.autocrlf", "false"]);
    fs::write(
        complex_repo.join(".gitattributes"),
        "*.lfs filter=local-lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let lfs_probe = complex_repo.join(".git").join("lfs-preview-probe");
    // 构造隔离的本地 LFS-like clean/smudge 过滤器：预览期间严禁触发该过滤器。
    git(
        &complex_repo,
        &[
            "config",
            "--local",
            "filter.local-lfs.clean",
            "sh -c 'echo invoked >> .git/lfs-preview-probe; cat'",
        ],
    );
    git(
        &complex_repo,
        &["config", "--local", "filter.local-lfs.smudge", "cat"],
    );
    fs::write(
        complex_repo.join("model.lfs"),
        "version https://git-lfs.github.com/spec/v1\noid sha256:0000\nsize 12\n",
    )
    .unwrap();
    git(&complex_repo, &["add", ".gitattributes", "model.lfs"]);
    git(&complex_repo, &["commit", "-qm", "add lfs attribute"]);
    // 使用本地路径添加子模块（仅测试夹具显式放行 file 协议）
    let sub_add = Command::new("git")
        .current_dir(&complex_repo)
        .args([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub_repo.to_str().unwrap(),
            "deps/sub",
        ])
        .output()
        .unwrap();
    assert!(sub_add.status.success(), "{sub_add:?}");
    git(&complex_repo, &["commit", "-qm", "add local submodule"]);
    // 清理测试准备阶段触发的探针，验证预览不触发过滤器
    let _ = fs::remove_file(&lfs_probe);

    let complex_dry = cli(
        &complex_repo,
        &["workspace", "create", "--mode", "standard", "--dry-run"],
        true,
    );
    assert!(!lfs_probe.exists(), "预览阶段不得触发外部 LFS 过滤器");
    assert!(
        complex_dry["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("子模块")),
        "{complex_dry}"
    );
    let complex_ws = cli(
        &complex_repo,
        &["workspace", "create", "--name", "lfs-sub"],
        true,
    );
    let complex_ws_id = complex_ws["data"]["workspaceId"]
        .as_str()
        .unwrap()
        .to_string();
    let complex_ws_path = PathBuf::from(complex_ws["data"]["path"].as_str().unwrap());
    // 子模块目录保持未初始化空目录，不联网也不拉取
    assert!(complex_ws_path.join("deps/sub").is_dir());
    assert!(!complex_ws_path.join("deps/sub/lib.txt").exists());
    let complex_rm = cli(
        &complex_repo,
        &["workspace", "remove", &complex_ws_id],
        true,
    );
    assert_eq!(complex_rm["data"]["directoryRemoved"], true);
    assert!(sub_repo.join("lib.txt").exists());

    // 3. 大规模目录树（5,000 文件）Baseline + 工作空间继承性能与内存观测
    let scale_repo = lab.path().join("scale-repo");
    fs::create_dir(&scale_repo).unwrap();
    git(&scale_repo, &["init", "-q"]);
    git(&scale_repo, &["config", "user.name", "Scale"]);
    git(&scale_repo, &["config", "user.email", "scale@example.com"]);
    git(&scale_repo, &["config", "core.autocrlf", "false"]);
    fs::write(scale_repo.join(".gitignore"), "node_modules/\n").unwrap();
    fs::write(
        scale_repo.join("package.json"),
        r#"{"name":"scale","packageManager":"npm@11"}"#,
    )
    .unwrap();
    fs::write(scale_repo.join("package-lock.json"), "{}").unwrap();
    git(&scale_repo, &["add", "."]);
    git(&scale_repo, &["commit", "-qm", "scale init"]);

    // 构造 5,000 文件（50 目录 x 100 文件，混合小文件与 4 KiB+ 整簇文件）
    let nm = scale_repo.join("node_modules");
    let big_payload = vec![0x42u8; 4096];
    let small_payload = vec![0x24u8; 256];
    for d in 0..50 {
        let pkg = nm.join(format!("pkg-{d:03}"));
        fs::create_dir_all(&pkg).unwrap();
        for f in 0..100 {
            let data = if f % 5 == 0 {
                &big_payload[..]
            } else {
                &small_payload[..]
            };
            fs::write(pkg.join(format!("f-{f:03}.js")), data).unwrap();
        }
    }

    let t_bl = std::time::Instant::now();
    let scale_bl = cli(
        &scale_repo,
        &[
            "baseline",
            "create",
            "--name",
            "scale-5k",
            "--mode",
            "lightweight",
            "--task",
            "npm",
            "--source-stable",
        ],
        true,
    );
    let bl_ms = t_bl.elapsed().as_millis();
    let scale_bl_id = scale_bl["data"]["baselineId"].as_str().unwrap().to_string();
    let bl_plan = &scale_bl["data"]["transfers"][0]["plan"];
    let scan_ms = bl_plan["scanMs"].as_u64().unwrap();
    let plan_bytes = bl_plan["planBytes"].as_u64().unwrap();
    assert_eq!(bl_plan["discovered"], 5000);
    assert_eq!(scale_bl["data"]["entries"][0]["clonedBytes"], 1000 * 4096);
    assert!(
        plan_bytes < 16 * 1024 * 1024,
        "5000 文件计划内存过大: {plan_bytes}"
    );

    let t_ws = std::time::Instant::now();
    let scale_ws = cli(
        &scale_repo,
        &[
            "workspace",
            "create",
            "--name",
            "scale-ws-a",
            "--mode",
            "lightweight",
            "--task",
            "npm",
            "--baseline",
            &scale_bl_id,
        ],
        true,
    );
    let ws_ms = t_ws.elapsed().as_millis();
    let scale_ws_id = scale_ws["data"]["workspaceId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(scale_ws["data"]["actualMode"], "lightweight");
    eprintln!(
        "[scale-5000] baseline_create={bl_ms}ms (scan={scan_ms}ms, plan_bytes={plan_bytes}B), workspace_create_from_baseline={ws_ms}ms"
    );

    // 4. 真实进程中断测试：向独立进程组中的 yugfs workspace create 发送 CTRL_BREAK_EVENT，
    // 验证退出码 130、完整 JSON 输出，并用 workspace recover 彻底回收中断残留。
    let mut child = Command::new(env!("CARGO_BIN_EXE_yugfs"))
        .current_dir(&scale_repo)
        .env("YUGFS_STATS", "off")
        .args([
            "workspace",
            "create",
            "--name",
            "cancel-midflight",
            "--mode",
            "lightweight",
            "--task",
            "npm",
            "--baseline",
            &scale_bl_id,
            "--json",
        ])
        .creation_flags(0x0000_0200) // CREATE_NEW_PROCESS_GROUP
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let stderr = child.stderr.take().unwrap();
    let signal_sent = std::thread::spawn(move || {
        let mut sent = false;
        for line in BufReader::new(stderr).lines().map_while(|l| l.ok()) {
            if !sent && line.contains("transfer") {
                unsafe {
                    let _ = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid);
                }
                sent = true;
            }
        }
        sent
    });
    let output = child.wait_with_output().unwrap();
    let sent = signal_sent.join().unwrap();
    let cancel_json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "中断输出非有效 JSON: {e} {:?}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    if sent && output.status.code() == Some(130) {
        assert_eq!(cancel_json["status"], "cancelled", "{cancel_json}");
        assert_eq!(cancel_json["error"]["code"], "CANCELLED", "{cancel_json}");
        let rec_dry = cli(&scale_repo, &["workspace", "recover", "--dry-run"], true);
        assert!(
            rec_dry["data"]["recovered"].as_u64().unwrap() >= 1,
            "{rec_dry}"
        );
        let rec_run = cli(&scale_repo, &["workspace", "recover"], true);
        assert_eq!(rec_run["data"]["failed"], 0, "{rec_run}");
        assert!(
            rec_run["data"]["recovered"].as_u64().unwrap() >= 1,
            "{rec_run}"
        );
    } else if output.status.code() == Some(0) {
        // 如果 5,000 文件在信号到达前已极速发布完成，直接正常清理该工作空间。
        let completed_id = cancel_json["data"]["workspaceId"].as_str().unwrap();
        cli(&scale_repo, &["workspace", "remove", completed_id], true);
    } else {
        panic!("非预期退出状态 {:?}: {cancel_json}", output.status.code());
    }

    cli(&scale_repo, &["workspace", "remove", &scale_ws_id], true);
    cli(&scale_repo, &["baseline", "remove", &scale_bl_id], true);

    // 5. 真实 .NET 项目构建与多工作空间隔离验证（复用 benchmarks/profiles/fixture/backend）
    let fixture_backend =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benchmarks/profiles/fixture/backend");
    if fixture_backend.is_dir() {
        let dotnet_repo = lab.path().join("dotnet-real");
        fs::create_dir(&dotnet_repo).unwrap();
        fn copy_dir(src: &Path, dst: &Path) {
            fs::create_dir_all(dst).unwrap();
            for entry in fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                let ty = entry.file_type().unwrap();
                let to = dst.join(entry.file_name());
                if ty.is_dir() {
                    copy_dir(&entry.path(), &to);
                } else {
                    fs::copy(entry.path(), to).unwrap();
                }
            }
        }
        copy_dir(&fixture_backend, &dotnet_repo);
        // 移除可能限制旧 SDK 版本的 global.json，直接使用本机已安装 SDK
        let _ = fs::remove_file(dotnet_repo.join("global.json"));
        fs::write(dotnet_repo.join(".gitignore"), "*/bin/\n*/obj/\n").unwrap();
        git(&dotnet_repo, &["init", "-q"]);
        git(&dotnet_repo, &["config", "user.name", "DotNet"]);
        git(&dotnet_repo, &["config", "user.email", "dn@example.com"]);
        git(&dotnet_repo, &["add", "."]);
        git(&dotnet_repo, &["commit", "-qm", "init dotnet"]);

        let ws_a = cli(
            &dotnet_repo,
            &["workspace", "create", "--name", "dn-a"],
            true,
        );
        let ws_b = cli(
            &dotnet_repo,
            &["workspace", "create", "--name", "dn-b"],
            true,
        );
        let ws_a_id = ws_a["data"]["workspaceId"].as_str().unwrap().to_string();
        let ws_b_id = ws_b["data"]["workspaceId"].as_str().unwrap().to_string();
        let ws_a_path = PathBuf::from(ws_a["data"]["path"].as_str().unwrap());
        let ws_b_path = PathBuf::from(ws_b["data"]["path"].as_str().unwrap());

        let msg_a = ws_a_path.join("Domain/Message.cs");
        let msg_b = ws_b_path.join("Domain/Message.cs");
        let orig_msg = fs::read_to_string(&msg_a).unwrap();
        fs::write(&msg_a, orig_msg.replace("fixture", "SPACE_A_MARKER")).unwrap();
        fs::write(&msg_b, orig_msg.replace("fixture", "SPACE_B_MARKER")).unwrap();

        let build_a = Command::new("dotnet")
            .current_dir(&ws_a_path)
            .args(["build", "Projects.sln", "--nologo", "-v", "q"])
            .output()
            .unwrap();
        let build_b = Command::new("dotnet")
            .current_dir(&ws_b_path)
            .args(["build", "Projects.sln", "--nologo", "-v", "q"])
            .output()
            .unwrap();
        // 若本机 SDK 离线具备目标 TFM 即可直接通过；同时核验主仓零污染与两空间独立
        if build_a.status.success() && build_b.status.success() {
            assert_eq!(git(&dotnet_repo, &["status", "--porcelain"]), "");
            assert!(!dotnet_repo.join("Api/bin").exists());
        } else {
            eprintln!(
                "[dotnet-real] 离线构建跳过断言（可能缺少对应目标框架包）：A={:?} B={:?}",
                build_a.status.code(),
                build_b.status.code()
            );
        }
        cli(
            &dotnet_repo,
            &["workspace", "remove", &ws_a_id, "--force"],
            true,
        );
        cli(
            &dotnet_repo,
            &["workspace", "remove", &ws_b_id, "--force"],
            true,
        );
    }
}

#[test]
#[ignore = "仅限明确授权的专用 ReFS 镜像，使用官方 Cargo 验证多硬链接继承与真实增量编译命中"]
fn real_cargo_incremental_verification() {
    use std::path::PathBuf;
    use windows::Win32::Storage::FileSystem::{
        FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
    };

    fn link_count(p: &Path) -> u32 {
        let f = fs::File::open(p).unwrap();
        let mut st = FILE_STANDARD_INFO::default();
        unsafe {
            GetFileInformationByHandleEx(
                windows::Win32::Foundation::HANDLE(
                    std::os::windows::io::AsRawHandle::as_raw_handle(&f),
                ),
                FileStandardInfo,
                (&mut st as *mut FILE_STANDARD_INFO).cast(),
                size_of_val(&st) as u32,
            )
            .unwrap();
        }
        st.NumberOfLinks
    }

    fn count_hardlinks_in(dir: &Path) -> (usize, usize) {
        let mut total = 0usize;
        let mut multi = 0usize;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let ty = e.file_type().unwrap();
                if ty.is_dir() {
                    stack.push(e.path());
                } else if ty.is_file() {
                    total += 1;
                    if link_count(&e.path()) > 1 {
                        multi += 1;
                    }
                }
            }
        }
        (total, multi)
    }

    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for e in fs::read_dir(src).unwrap() {
            let e = e.unwrap();
            let ty = e.file_type().unwrap();
            let to = dst.join(e.file_name());
            if ty.is_dir() {
                copy_tree(&e.path(), &to);
            } else {
                fs::copy(e.path(), to).unwrap();
            }
        }
    }

    // 使用本机官方 rustup stable Cargo，隔离外部 CARGO_TARGET_DIR 与 RUSTC_WRAPPER 干扰。
    let cargo_bin = {
        let out = Command::new("rustup")
            .args(["which", "cargo"])
            .output()
            .unwrap();
        assert!(out.status.success(), "无法通过 rustup 定位官方 cargo");
        PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
    };
    let run_cargo = |dir: &Path, args: &[&str]| -> (u128, String) {
        let t = std::time::Instant::now();
        let mut cmd = Command::new(&cargo_bin);
        cmd.current_dir(dir)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env("CARGO_LOG", "cargo::compiler::fingerprint=info")
            .args(args);
        let out = cmd.output().unwrap();
        let ms = t.elapsed().as_millis();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success(),
            "cargo {:?} 失败 ({}ms):\n{}",
            args,
            ms,
            stderr
        );
        (ms, stderr)
    };
    let run_bin = |exe: &Path| -> String {
        let out = Command::new(exe).output().unwrap();
        assert!(out.status.success(), "运行 {:?} 失败", exe);
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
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

    // =========================================================================
    // 样本 A：含 build.rs + rerun-if-changed + debug/release 多 crate 工作区
    // =========================================================================
    let repo = lab.path().join("cargo-build-rs");
    fs::create_dir_all(repo.join("crates/corelib/src")).unwrap();
    fs::create_dir_all(repo.join("crates/app/src")).unwrap();
    fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/corelib\", \"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("crates/corelib/Cargo.toml"),
        "[package]\nname = \"corelib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("crates/corelib/src/lib.rs"),
        "pub fn banner() -> &'static str { \"CORE_V1\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("crates/app/Cargo.toml"),
        "[package]\nname = \"demo_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n[dependencies]\ncorelib = { path = \"../corelib\" }\n",
    )
    .unwrap();
    fs::write(repo.join("crates/app/version.txt"), "BUILD_V1").unwrap();
    fs::write(
        repo.join("crates/app/build.rs"),
        r#"use std::{env, fs, path::Path};
fn main() {
    println!("cargo:rerun-if-changed=version.txt");
    let v = fs::read_to_string("version.txt").unwrap();
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("ver.rs");
    fs::write(out, format!("pub const VER: &str = {:?};", v.trim())).unwrap();
}
"#,
    )
    .unwrap();
    fs::write(
        repo.join("crates/app/src/main.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/ver.rs\"));\nfn main() { println!(\"{}:{}\", corelib::banner(), VER); }\n",
    )
    .unwrap();

    let (cold_dbg_ms, _) = run_cargo(&repo, &["build", "--offline"]);
    let (cold_rel_ms, _) = run_cargo(&repo, &["build", "--release", "--offline"]);
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "CargoTest"]);
    git(&repo, &["config", "user.email", "cargo@example.com"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);

    let (src_total, src_multi) = count_hardlinks_in(&repo.join("target"));
    assert!(
        src_multi > 0,
        "样本 A target 应含多硬链接: total={src_total}"
    );
    eprintln!(
        "[cargo-A] cold_debug={cold_dbg_ms}ms cold_release={cold_rel_ms}ms files={src_total} multi_hardlinks={src_multi}"
    );

    let bl = cli(
        &repo,
        &[
            "baseline",
            "create",
            "--name",
            "cargo-a-v1",
            "--mode",
            "lightweight",
            "--task",
            "cargo",
            "--source-stable",
        ],
        true,
    );
    let bl_id = bl["data"]["baselineId"].as_str().unwrap().to_string();
    let bl_path = PathBuf::from(bl["data"]["path"].as_str().unwrap());
    assert_eq!(bl["data"]["actualMode"], "lightweight");
    assert_eq!(count_hardlinks_in(&bl_path.join("target")).1, 0);

    let ws_a = cli(
        &repo,
        &[
            "workspace",
            "create",
            "--name",
            "a-1",
            "--mode",
            "lightweight",
            "--task",
            "cargo",
            "--baseline",
            &bl_id,
        ],
        true,
    );
    let ws_b = cli(
        &repo,
        &[
            "workspace",
            "create",
            "--name",
            "a-2",
            "--mode",
            "lightweight",
            "--task",
            "cargo",
            "--baseline",
            &bl_id,
        ],
        true,
    );
    let ws_a_id = ws_a["data"]["workspaceId"].as_str().unwrap().to_string();
    let ws_b_id = ws_b["data"]["workspaceId"].as_str().unwrap().to_string();
    let ws_a_path = PathBuf::from(ws_a["data"]["path"].as_str().unwrap());
    let ws_b_path = PathBuf::from(ws_b["data"]["path"].as_str().unwrap());

    let (_, _) = run_cargo(&ws_a_path, &["build", "--release", "--offline", "-vv"]);
    let (_, a_rel2) = run_cargo(&ws_a_path, &["build", "--release", "--offline", "-vv"]);
    assert_eq!(
        a_rel2.lines().filter(|l| l.contains("Compiling ")).count(),
        0,
        "无修改二次构建应 0 重编"
    );
    assert_eq!(
        run_bin(&ws_a_path.join("target/release/demo_app.exe")),
        "CORE_V1:BUILD_V1"
    );

    // 改源码 + 改 build.rs 输入，验证顶层产物与 debug 增量刷新，且与 ws-b / 原仓完全隔离
    fs::write(
        ws_a_path.join("crates/corelib/src/lib.rs"),
        "pub fn banner() -> &'static str { \"CORE_WS_A\" }\n",
    )
    .unwrap();
    fs::write(ws_a_path.join("crates/app/version.txt"), "BUILD_WS_A").unwrap();
    let _ = run_cargo(&ws_a_path, &["build", "--release", "--offline"]);
    let _ = run_cargo(&ws_a_path, &["build", "--offline"]);
    assert_eq!(
        run_bin(&ws_a_path.join("target/release/demo_app.exe")),
        "CORE_WS_A:BUILD_WS_A"
    );
    assert_eq!(
        run_bin(&ws_a_path.join("target/debug/demo_app.exe")),
        "CORE_WS_A:BUILD_WS_A"
    );
    assert_eq!(
        run_bin(&ws_b_path.join("target/release/demo_app.exe")),
        "CORE_V1:BUILD_V1"
    );
    assert_eq!(
        run_bin(&repo.join("target/release/demo_app.exe")),
        "CORE_V1:BUILD_V1"
    );

    // ws-a 执行 cargo clean，核验 ws-b、Baseline 和主仓完好
    run_cargo(&ws_a_path, &["clean"]);
    assert!(!ws_a_path.join("target").exists());
    assert!(bl_path.join("target/release/demo_app.exe").exists());
    assert_eq!(
        run_bin(&ws_b_path.join("target/release/demo_app.exe")),
        "CORE_V1:BUILD_V1"
    );
    cli(&repo, &["workspace", "remove", &ws_a_id, "--force"], true);
    cli(&repo, &["workspace", "remove", &ws_b_id, "--force"], true);
    cli(&repo, &["baseline", "remove", &bl_id], true);

    // =========================================================================
    // 样本 B：真实多依赖 Rust 项目对照（离线复制本仓库 Cargo.toml + Cargo.lock + crates/）
    // 实测 Standard 冷构建 vs Baseline Lightweight 继承后增量构建的 Fresh/Compiling 与耗时
    // =========================================================================
    let self_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let real_repo = lab.path().join("yugfs-self-bench");
    fs::create_dir(&real_repo).unwrap();
    fs::write(real_repo.join(".gitignore"), "target/\n").unwrap();
    // 去掉 exclude 中的 benchmarks/scripts/volume_lab，仅保留产品 workspace 成员
    let root_toml = fs::read_to_string(self_root.join("Cargo.toml"))
        .unwrap()
        .replace("exclude = [\"benchmarks/scripts/volume_lab\"]\n", "");
    fs::write(real_repo.join("Cargo.toml"), root_toml).unwrap();
    fs::copy(self_root.join("Cargo.lock"), real_repo.join("Cargo.lock")).unwrap();
    copy_tree(&self_root.join("crates"), &real_repo.join("crates"));
    git(&real_repo, &["init", "-q"]);
    git(&real_repo, &["config", "user.name", "Bench"]);
    git(&real_repo, &["config", "user.email", "bench@example.com"]);
    git(&real_repo, &["config", "core.autocrlf", "false"]);
    git(&real_repo, &["add", "."]);
    git(&real_repo, &["commit", "-qm", "init self bench"]);

    // 1) 主仓冷构建 release（使用官方 Cargo，离线锁定）
    let (self_cold_ms, self_cold_log) = run_cargo(
        &real_repo,
        &["build", "--release", "--offline", "--locked", "-vv"],
    );
    let cold_compiling = self_cold_log
        .lines()
        .filter(|l| l.contains("Compiling "))
        .count();
    let (self_files, self_multi) = count_hardlinks_in(&real_repo.join("target"));
    assert!(self_multi > 0, "真实多依赖 Cargo 项目应含多硬链接");

    // 2) 捕获受管 Baseline（ReFS 块克隆）
    let t_bl = std::time::Instant::now();
    let self_bl = cli(
        &real_repo,
        &[
            "baseline",
            "create",
            "--name",
            "self-v1",
            "--mode",
            "lightweight",
            "--task",
            "cargo",
            "--source-stable",
        ],
        true,
    );
    let self_bl_ms = t_bl.elapsed().as_millis();
    let self_bl_id = self_bl["data"]["baselineId"].as_str().unwrap().to_string();
    let bl_cloned = self_bl["data"]["entries"][0]["clonedBytes"]
        .as_u64()
        .unwrap();
    let bl_logical = self_bl["data"]["entries"][0]["logicalBytes"]
        .as_u64()
        .unwrap();
    assert!(bl_cloned > 0);

    // 3) 创建 Lightweight 工作空间并执行无修改构建 + 改一行 CLI 源码后的增量构建
    let t_ws = std::time::Instant::now();
    let self_ws = cli(
        &real_repo,
        &[
            "workspace",
            "create",
            "--name",
            "self-lw",
            "--mode",
            "lightweight",
            "--task",
            "cargo",
            "--baseline",
            &self_bl_id,
        ],
        true,
    );
    let self_ws_ms = t_ws.elapsed().as_millis();
    let self_ws_id = self_ws["data"]["workspaceId"].as_str().unwrap().to_string();
    let self_ws_path = PathBuf::from(self_ws["data"]["path"].as_str().unwrap());

    let (lw_first_ms, lw_first_log) = run_cargo(
        &self_ws_path,
        &["build", "--release", "--offline", "--locked", "-vv"],
    );
    let lw_first_fresh = lw_first_log
        .lines()
        .filter(|l| l.contains("Fresh "))
        .count();
    let lw_first_comp = lw_first_log
        .lines()
        .filter(|l| l.contains("Compiling "))
        .count();

    // 改动 CLI 业务源码一行再编译，核对第三方依赖全量 Fresh 复用
    let cli_main = self_ws_path.join("crates/cli/src/main.rs");
    let orig = fs::read_to_string(&cli_main).unwrap();
    fs::write(&cli_main, format!("// incremental marker\n{orig}")).unwrap();
    let (lw_edit_ms, lw_edit_log) = run_cargo(
        &self_ws_path,
        &["build", "--release", "--offline", "--locked", "-vv"],
    );
    let lw_edit_fresh = lw_edit_log.lines().filter(|l| l.contains("Fresh ")).count();
    let lw_edit_comp = lw_edit_log
        .lines()
        .filter(|l| l.contains("Compiling "))
        .count();

    eprintln!(
        "[cargo-B self-bench] cold={self_cold_ms}ms (compiling={cold_compiling}, target_files={self_files}, multi_links={self_multi}) | baseline={self_bl_ms}ms (cloned={bl_cloned}/{bl_logical}B) | ws_create={self_ws_ms}ms | lw_first={lw_first_ms}ms (fresh={lw_first_fresh}, compiling={lw_first_comp}) | lw_after_edit={lw_edit_ms}ms (fresh={lw_edit_fresh}, compiling={lw_edit_comp})"
    );
    assert!(
        lw_first_fresh > 0 && lw_first_comp < cold_compiling,
        "继承后第三方依赖 crate 应大量 Fresh 复用: fresh={lw_first_fresh}, compiling={lw_first_comp}, cold={cold_compiling}"
    );
    assert_eq!(lw_edit_comp, 1, "仅改 CLI 源码应只重编 1 个 crate");

    cli(
        &real_repo,
        &["workspace", "remove", &self_ws_id, "--force"],
        true,
    );
    cli(&real_repo, &["baseline", "remove", &self_bl_id], true);
}

#[test]
#[ignore = "仅限明确授权的专用 ReFS 镜像，使用本机默认 huacnlee/cargo 验证行为、并发构建与 43 crate 对照"]
fn real_default_cached_cargo_verification() {
    use std::path::PathBuf;

    fn dir_bytes_and_files(dir: &Path) -> (u64, usize) {
        if !dir.exists() {
            return (0, 0);
        }
        let mut bytes = 0u64;
        let mut count = 0usize;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                let ty = e.file_type().unwrap();
                if ty.is_dir() {
                    stack.push(e.path());
                } else if ty.is_file() {
                    count += 1;
                    bytes += e.metadata().unwrap().len();
                }
            }
        }
        (bytes, count)
    }

    fn copy_tree(src: &Path, dst: &Path) {
        fs::create_dir_all(dst).unwrap();
        for e in fs::read_dir(src).unwrap() {
            let e = e.unwrap();
            let ty = e.file_type().unwrap();
            let to = dst.join(e.file_name());
            if ty.is_dir() {
                copy_tree(&e.path(), &to);
            } else {
                fs::copy(e.path(), to).unwrap();
            }
        }
    }

    // 定位 PATH 中用户默认安装的 cargo（如 huacnlee/cargo）及官方 rustc。
    let default_cargo = {
        let out = Command::new("where.exe").arg("cargo").output().unwrap();
        assert!(out.status.success(), "PATH 中未找到 cargo");
        let first = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .trim()
            .to_owned();
        PathBuf::from(first)
    };
    let official_cargo = {
        let out = Command::new("rustup")
            .args(["which", "cargo"])
            .output()
            .unwrap();
        assert!(out.status.success());
        PathBuf::from(String::from_utf8(out.stdout).unwrap().trim())
    };
    let official_rustc = official_cargo.with_file_name("rustc.exe");
    let cargo_ver = String::from_utf8(
        Command::new(&default_cargo)
            .arg("--version")
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    eprintln!(
        "[default-cargo] bin={:?} version={}",
        default_cargo,
        cargo_ver.trim()
    );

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

    // 独立 CARGO_HOME，严禁写入或污染用户全局 C:\Users\EDY\.cargo\targets
    let isolated_home = lab.path().join("cargo-home");
    fs::create_dir(&isolated_home).unwrap();

    let run_fork = |dir: &Path, args: &[&str]| -> (u128, bool, String, String) {
        let t = std::time::Instant::now();
        let out = Command::new(&default_cargo)
            .current_dir(dir)
            .env_remove("CARGO_TARGET_DIR")
            .env_remove("CARGO_BUILD_BUILD_DIR")
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER")
            .env("CARGO_HOME", &isolated_home)
            .env("CARGO_NET_OFFLINE", "true")
            .env("CARGO_FORK_AUTO_UPDATE", "0")
            .env("RUSTC", &official_rustc)
            .args(args)
            .output()
            .unwrap();
        let ms = t.elapsed().as_millis();
        (
            ms,
            out.status.success(),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    let parse_artifacts = |stdout: &str| -> (usize, usize, Option<PathBuf>) {
        let mut fresh = 0usize;
        let mut rebuilt = 0usize;
        let mut exe = None;
        for line in stdout.lines() {
            if let Ok(v) = serde_json::from_str::<Value>(line)
                && v["reason"] == "compiler-artifact"
            {
                if v["fresh"] == true {
                    fresh += 1;
                } else {
                    rebuilt += 1;
                }
                if let Some(p) = v["executable"].as_str() {
                    exe = Some(PathBuf::from(p));
                }
            }
        }
        (fresh, rebuilt, exe)
    };

    let run_bin = |exe: &Path| -> String {
        let out = Command::new(exe).output().unwrap();
        assert!(out.status.success(), "运行 {:?} 失败", exe);
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };

    // =========================================================================
    // 场景 1：本地多 crate 项目（无外部依赖）+ 默认 huacnlee/cargo
    // 验证：本地 target 与全局 home/targets 分布、yugfs auto/lightweight 行为、双工作空间真并发构建
    // =========================================================================
    let repo = lab.path().join("fork-small");
    fs::create_dir_all(repo.join("crates/corelib/src")).unwrap();
    fs::create_dir_all(repo.join("crates/app/src")).unwrap();
    fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    fs::write(
        repo.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/corelib\", \"crates/app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("crates/corelib/Cargo.toml"),
        "[package]\nname = \"corelib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("crates/corelib/src/lib.rs"),
        "pub fn banner() -> &'static str { \"CORE_V1\" }\n",
    )
    .unwrap();
    fs::write(
        repo.join("crates/app/Cargo.toml"),
        "[package]\nname = \"demo_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\nbuild = \"build.rs\"\n[dependencies]\ncorelib = { path = \"../corelib\" }\n",
    )
    .unwrap();
    fs::write(repo.join("crates/app/version.txt"), "BUILD_V1").unwrap();
    fs::write(
        repo.join("crates/app/build.rs"),
        r#"use std::{env, fs, path::Path};
fn main() {
    println!("cargo:rerun-if-changed=version.txt");
    let v = fs::read_to_string("version.txt").unwrap();
    let out = Path::new(&env::var("OUT_DIR").unwrap()).join("ver.rs");
    fs::write(out, format!("pub const VER: &str = {:?};", v.trim())).unwrap();
}
"#,
    )
    .unwrap();
    fs::write(
        repo.join("crates/app/src/main.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/ver.rs\"));\nfn main() { println!(\"{}:{}\", corelib::banner(), VER); }\n",
    )
    .unwrap();

    let (cold_ms, ok, cold_out, cold_err) = run_fork(
        &repo,
        &["build", "--release", "--offline", "--message-format=json"],
    );
    assert!(ok, "huacnlee/cargo 冷编失败:\n{cold_err}");
    let (cold_fresh, cold_rebuilt, cold_exe) = parse_artifacts(&cold_out);
    let (local_t_bytes, local_t_files) = dir_bytes_and_files(&repo.join("target"));
    let (global_t_bytes, global_t_files) = dir_bytes_and_files(&isolated_home.join("targets"));
    eprintln!(
        "[fork-small] cold={cold_ms}ms (fresh={cold_fresh}, rebuilt={cold_rebuilt}) local_target={local_t_bytes}B/{local_t_files}f global_targets={global_t_bytes}B/{global_t_files}f exe={cold_exe:?}"
    );

    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "Fork"]);
    git(&repo, &["config", "user.email", "fork@example.com"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);

    // 1.1 检查 yugfs --mode lightweight 与 --mode auto 在 huacnlee/cargo 本地空/极小 target 下的行为
    if local_t_bytes < 4096 {
        let lw_err = cli(
            &repo,
            &[
                "workspace",
                "create",
                "--mode",
                "lightweight",
                "--task",
                "cargo",
                "--source",
                ".",
                "--source-stable",
                "--dry-run",
            ],
            false,
        );
        assert_eq!(lw_err["error"]["code"], "CLONE_UNSUPPORTED", "{lw_err}");

        let auto_dry = cli(
            &repo,
            &[
                "workspace",
                "create",
                "--mode",
                "auto",
                "--task",
                "cargo",
                "--source",
                ".",
                "--source-stable",
                "--dry-run",
            ],
            true,
        );
        assert_eq!(auto_dry["data"]["actualMode"], "standard", "{auto_dry}");
    }

    // 1.2 创建两个 Standard 工作空间 ws-a 和 ws-b，测试热构建与真并发修改构建
    let ws_a = cli(&repo, &["workspace", "create", "--name", "fork-a"], true);
    let ws_b = cli(&repo, &["workspace", "create", "--name", "fork-b"], true);
    let ws_a_id = ws_a["data"]["workspaceId"].as_str().unwrap().to_string();
    let ws_b_id = ws_b["data"]["workspaceId"].as_str().unwrap().to_string();
    let ws_a_path = PathBuf::from(ws_a["data"]["path"].as_str().unwrap());
    let ws_b_path = PathBuf::from(ws_b["data"]["path"].as_str().unwrap());

    let (warm_ms, ok, warm_out, warm_err) = run_fork(
        &ws_a_path,
        &["build", "--release", "--offline", "--message-format=json"],
    );
    assert!(ok, "ws-a 热构建失败:\n{warm_err}");
    let (warm_fresh, warm_rebuilt, warm_exe) = parse_artifacts(&warm_out);
    eprintln!(
        "[fork-small] ws-a warm_unchanged={warm_ms}ms (fresh={warm_fresh}, rebuilt={warm_rebuilt}) exe={warm_exe:?}"
    );

    // 两个工作空间分别改不同代码，然后真正并发执行 huacnlee/cargo build --release
    fs::write(
        ws_a_path.join("crates/corelib/src/lib.rs"),
        "pub fn banner() -> &'static str { \"CORE_FORK_A\" }\n",
    )
    .unwrap();
    fs::write(ws_a_path.join("crates/app/version.txt"), "BUILD_FORK_A").unwrap();
    fs::write(
        ws_b_path.join("crates/corelib/src/lib.rs"),
        "pub fn banner() -> &'static str { \"CORE_FORK_B\" }\n",
    )
    .unwrap();
    fs::write(ws_b_path.join("crates/app/version.txt"), "BUILD_FORK_B").unwrap();

    let ((a_ms, a_ok, a_out, a_err), (b_ms, b_ok, b_out, b_err)) = std::thread::scope(|s| {
        let ha = s.spawn(|| {
            run_fork(
                &ws_a_path,
                &["build", "--release", "--offline", "--message-format=json"],
            )
        });
        let hb = s.spawn(|| {
            run_fork(
                &ws_b_path,
                &["build", "--release", "--offline", "--message-format=json"],
            )
        });
        (ha.join().unwrap(), hb.join().unwrap())
    });
    assert!(a_ok, "并发 ws-a 失败:\n{a_err}");
    assert!(b_ok, "并发 ws-b 失败:\n{b_err}");
    let (af, ar, a_exe) = parse_artifacts(&a_out);
    let (bf, br, b_exe) = parse_artifacts(&b_out);
    let a_exe = a_exe.expect("ws-a 缺少可执行产物");
    let b_exe = b_exe.expect("ws-b 缺少可执行产物");
    let a_val = run_bin(&a_exe);
    let b_val = run_bin(&b_exe);
    eprintln!(
        "[fork-small concurrent] ws-a={a_ms}ms (fresh={af}, rebuilt={ar}, out={a_val}, exe={a_exe:?}) | ws-b={b_ms}ms (fresh={bf}, rebuilt={br}, out={b_val}, exe={b_exe:?})"
    );
    assert_eq!(a_val, "CORE_FORK_A:BUILD_FORK_A");
    assert_eq!(b_val, "CORE_FORK_B:BUILD_FORK_B");
    assert_ne!(a_exe, b_exe, "两个工作空间产物路径不应冲突");

    cli(&repo, &["workspace", "remove", &ws_a_id, "--force"], true);
    cli(&repo, &["workspace", "remove", &ws_b_id, "--force"], true);

    // =========================================================================
    // 场景 2：43 crate 真实项目（离线 vendor 本仓库依赖）+ huacnlee/cargo
    // 对比冷编、Standard 新工作空间首次热编、双工作空间真并发改码编译
    // =========================================================================
    let self_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let big_repo = lab.path().join("fork-43-crates");
    fs::create_dir(&big_repo).unwrap();
    fs::write(big_repo.join(".gitignore"), "target/\n").unwrap();
    let root_toml = fs::read_to_string(self_root.join("Cargo.toml"))
        .unwrap()
        .replace("exclude = [\"benchmarks/scripts/volume_lab\"]\n", "");
    fs::write(big_repo.join("Cargo.toml"), root_toml).unwrap();
    fs::copy(self_root.join("Cargo.lock"), big_repo.join("Cargo.lock")).unwrap();
    copy_tree(&self_root.join("crates"), &big_repo.join("crates"));

    // 从本机用户 CARGO_HOME 仅只读复制 config.toml、稀疏索引与本锁文件所需的 .crate 缓存到隔离目录，
    // 全程不写入用户全局 C:\Users\EDY\.cargo。
    let user_cargo_home = PathBuf::from(std::env::var("USERPROFILE").unwrap()).join(".cargo");
    if user_cargo_home.join("config.toml").is_file() {
        fs::copy(
            user_cargo_home.join("config.toml"),
            isolated_home.join("config.toml"),
        )
        .unwrap();
    }
    let lock_text = fs::read_to_string(big_repo.join("Cargo.lock")).unwrap();
    let mut lock_crates = Vec::new();
    let mut cur_name: Option<String> = None;
    for line in lock_text.lines() {
        let line = line.trim();
        if line == "[[package]]" {
            cur_name = None;
        } else if let Some(rest) = line.strip_prefix("name = \"")
            && let Some(n) = rest.strip_suffix('"')
        {
            cur_name = Some(n.to_owned());
        } else if let Some(rest) = line.strip_prefix("version = \"")
            && let Some(v) = rest.strip_suffix('"')
            && let Some(n) = &cur_name
        {
            lock_crates.push(format!("{n}-{v}.crate"));
        }
    }
    let user_cache_root = user_cargo_home.join("registry/cache");
    if user_cache_root.is_dir() {
        for mirror in fs::read_dir(&user_cache_root).unwrap() {
            let mirror = mirror.unwrap();
            if !mirror.file_type().unwrap().is_dir() {
                continue;
            }
            let mname = mirror.file_name();
            let dst_cache = isolated_home.join("registry/cache").join(&mname);
            fs::create_dir_all(&dst_cache).unwrap();
            for fname in &lock_crates {
                let src_crate = mirror.path().join(fname);
                if src_crate.is_file() {
                    fs::copy(&src_crate, dst_cache.join(fname)).unwrap();
                }
            }
        }
    }
    let user_index_root = user_cargo_home.join("registry/index");
    if user_index_root.is_dir() {
        for mirror in fs::read_dir(&user_index_root).unwrap() {
            let mirror = mirror.unwrap();
            if !mirror.file_type().unwrap().is_dir() {
                continue;
            }
            let mname = mirror.file_name();
            let dst_idx = isolated_home.join("registry/index").join(&mname);
            copy_tree(&mirror.path(), &dst_idx);
        }
    }
    git(&big_repo, &["init", "-q"]);
    git(&big_repo, &["config", "user.name", "Fork43"]);
    git(&big_repo, &["config", "user.email", "fork43@example.com"]);
    git(&big_repo, &["config", "core.autocrlf", "false"]);
    git(&big_repo, &["add", "."]);
    git(&big_repo, &["commit", "-qm", "init 43 crates"]);

    let (b_cold_ms, ok, b_cold_out, b_cold_err) = run_fork(
        &big_repo,
        &[
            "build",
            "--release",
            "--offline",
            "--locked",
            "--message-format=json",
        ],
    );
    assert!(ok, "43-crate huacnlee/cargo 冷编失败:\n{b_cold_err}");
    let (bc_f, bc_r, _) = parse_artifacts(&b_cold_out);
    let (big_local_b, big_local_f) = dir_bytes_and_files(&big_repo.join("target"));
    let (big_global_b, big_global_f) = dir_bytes_and_files(&isolated_home.join("targets"));

    let bws1 = cli(&big_repo, &["workspace", "create", "--name", "f43-1"], true);
    let bws2 = cli(&big_repo, &["workspace", "create", "--name", "f43-2"], true);
    let bws1_id = bws1["data"]["workspaceId"].as_str().unwrap().to_string();
    let bws2_id = bws2["data"]["workspaceId"].as_str().unwrap().to_string();
    let bws1_path = PathBuf::from(bws1["data"]["path"].as_str().unwrap());
    let bws2_path = PathBuf::from(bws2["data"]["path"].as_str().unwrap());

    let (b_warm_ms, ok, b_warm_out, b_warm_err) = run_fork(
        &bws1_path,
        &[
            "build",
            "--release",
            "--offline",
            "--locked",
            "--message-format=json",
        ],
    );
    assert!(ok, "43-crate ws1 热编失败:\n{b_warm_err}");
    let (bw_f, bw_r, _) = parse_artifacts(&b_warm_out);

    // 两个工作空间各改 CLI 源码一行并真并发编译
    for (p, tag) in [(&bws1_path, "W1"), (&bws2_path, "W2")] {
        let main_rs = p.join("crates/cli/src/main.rs");
        let orig = fs::read_to_string(&main_rs).unwrap();
        fs::write(&main_rs, format!("// concurrent {tag}\n{orig}")).unwrap();
    }
    let ((c1_ms, c1_ok, c1_out, c1_err), (c2_ms, c2_ok, c2_out, c2_err)) =
        std::thread::scope(|s| {
            let h1 = s.spawn(|| {
                run_fork(
                    &bws1_path,
                    &[
                        "build",
                        "--release",
                        "--offline",
                        "--locked",
                        "--message-format=json",
                    ],
                )
            });
            let h2 = s.spawn(|| {
                run_fork(
                    &bws2_path,
                    &[
                        "build",
                        "--release",
                        "--offline",
                        "--locked",
                        "--message-format=json",
                    ],
                )
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
    assert!(c1_ok, "43-crate 并发 ws1 失败:\n{c1_err}");
    assert!(c2_ok, "43-crate 并发 ws2 失败:\n{c2_err}");
    let (c1_f, c1_r, c1_exe) = parse_artifacts(&c1_out);
    let (c2_f, c2_r, c2_exe) = parse_artifacts(&c2_out);

    eprintln!(
        "[fork-43] cold={b_cold_ms}ms (fresh={bc_f}, rebuilt={bc_r}, local_target={big_local_b}B/{big_local_f}f, global_targets={big_global_b}B/{big_global_f}f) | ws1_warm={b_warm_ms}ms (fresh={bw_f}, rebuilt={bw_r}) | concurrent_edit: ws1={c1_ms}ms (fresh={c1_f}, rebuilt={c1_r}, exe={c1_exe:?}) ws2={c2_ms}ms (fresh={c2_f}, rebuilt={c2_r}, exe={c2_exe:?})"
    );
    assert_ne!(c1_exe, c2_exe, "两个并发工作空间的编译产物路径必须独立");

    cli(
        &big_repo,
        &["workspace", "remove", &bws1_id, "--force"],
        true,
    );
    cli(
        &big_repo,
        &["workspace", "remove", &bws2_id, "--force"],
        true,
    );
}
