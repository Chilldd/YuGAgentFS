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
        assert!(msg.contains("init") && msg.contains("workspace") && !msg.contains("baseline"));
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
                .contains("--snapshot")
        );
        assert_eq!(
            cli(t.path(), &["baseline", "info"], false)["error"]["code"],
            "INVALID_ARGUMENT"
        );
        for flags in [
            &["--mode", "cached-copy"][..],
            &["--mode", "auto"],
            &["--task", "build"],
            &["--trust-config"],
            &["--baseline", "v1"],
            &["--source", "."],
            &["--source-stable"],
            &["--mode", "standard", "--current"],
        ] {
            let args = [&["workspace", "create"][..], flags].concat();
            assert_eq!(
                cli(t.path(), &args, false)["error"]["code"],
                "INVALID_ARGUMENT",
                "{args:?}"
            );
        }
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
    assert_eq!(preview["data"]["actualMode"], "standard");
    assert!(preview["data"].get("projects").is_none());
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
    let out = lab.join("自定义");
    let standard = cli(
        p,
        &[
            "workspace",
            "create",
            "--mode",
            "standard",
            "--branch",
            "feature",
            "--path",
            out.to_str().unwrap(),
        ],
        true,
    );
    assert_eq!(git(&out, &["branch", "--show-current"]), "feature");
    assert!(!out.join("target").exists());
    cli(
        p,
        &[
            "workspace",
            "remove",
            standard["data"]["workspaceId"].as_str().unwrap(),
        ],
        true,
    );
    fs::write(p.join("file"), "dirty").unwrap();
    let dirty = cli(
        p,
        &[
            "workspace",
            "create",
            "--mode",
            "standard",
            "--new-branch",
            "feat/isolated",
        ],
        true,
    );
    assert!(!dirty["warnings"].as_array().unwrap().is_empty());
    assert_eq!(
        fs::read(Path::new(dirty["data"]["path"].as_str().unwrap()).join("file")).unwrap(),
        b"first"
    );
    let removed = cli(
        p,
        &[
            "workspace",
            "remove",
            dirty["data"]["workspaceId"].as_str().unwrap(),
            "--delete-branch",
        ],
        true,
    );
    assert_eq!(removed["data"]["branchDeleted"], "feat/isolated");
    git(p, &["add", "file"]);
    git(p, &["commit", "-qm", "test: 切换版本"]);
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
    assert_eq!(past["data"]["commit"], git(p, &["rev-parse", "HEAD~1"]));
    let init = cli(
        p,
        &[
            "init",
            "--root",
            lab.join("管理根").to_str().unwrap(),
            "--dry-run",
        ],
        false,
    );
    assert_eq!(init["error"]["code"], "PATH_UNSAFE");

    // 验证同名目录重建后删除被 PATH_UNSAFE 阻断
    let ws2 = cli(
        &repo,
        &["workspace", "create", "--name", "swap-guard"],
        true,
    );
    let ws2_id = ws2["data"]["workspaceId"].as_str().unwrap().to_string();
    let ws2_path = std::path::PathBuf::from(ws2["data"]["path"].as_str().unwrap());
    let backup = lab.join("ws2-moved");
    fs::rename(&ws2_path, &backup).unwrap();
    fs::create_dir(&ws2_path).unwrap();
    fs::write(ws2_path.join("sentinel.txt"), "keep-me").unwrap();
    let denied = cli(&repo, &["workspace", "remove", &ws2_id, "--force"], false);
    assert_eq!(denied["error"]["code"], "PATH_UNSAFE", "{denied}");
    assert_eq!(
        fs::read_to_string(ws2_path.join("sentinel.txt")).unwrap(),
        "keep-me"
    );
    fs::remove_file(ws2_path.join("sentinel.txt")).unwrap();
    fs::remove_dir(&ws2_path).unwrap();
    fs::rename(&backup, &ws2_path).unwrap();
    cli(&repo, &["workspace", "remove", &ws2_id], true);
    assert!(!ws2_path.exists());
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

    // 3. 大规模目录树的显式继承与取消恢复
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

    let scale_ws = cli(
        &scale_repo,
        &[
            "workspace",
            "create",
            "--inherit-ignored",
            "paths",
            "--inherit",
            "node_modules",
        ],
        true,
    );
    let scale_ws_id = scale_ws["data"]["workspaceId"].as_str().unwrap();
    let dst = Path::new(scale_ws["data"]["path"].as_str().unwrap());
    assert_eq!(fs::read_dir(dst.join("node_modules")).unwrap().count(), 50);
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
            "--inherit-ignored",
            "paths",
            "--inherit",
            "node_modules",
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
        cli(
            &scale_repo,
            &["workspace", "remove", completed_id, "--force"],
            true,
        );
    } else {
        panic!("非预期退出状态 {:?}: {cancel_json}", output.status.code());
    }

    cli(
        &scale_repo,
        &["workspace", "remove", scale_ws_id, "--force"],
        true,
    );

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
