use serde_json::Value;
use std::{fs, path::Path, process::Command};
fn cli(root: &Path, args: &[&str], code: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_yugfs"))
        .current_dir(root)
        .env("YUGFS_HOME", root.join("registry"))
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(code), "{v}");
    assert_eq!(v["schemaVersion"], 1);
    assert!(!v["operationId"].as_str().unwrap().is_empty());
    assert_eq!(v["success"], code == 0);
    assert_eq!(v["error"].is_null(), code == 0);
    assert!(v["warnings"].is_array());
    if code != 0 {
        assert!(v["error"]["stage"].is_string() && v["error"]["code"].is_string())
    }
    v
}
#[test]
fn six_commands() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    fs::write(p.join("source"), "abc").unwrap();
    let doc = cli(p, &["doctor"], 0);
    assert!(doc["data"]["isAdmin"].is_boolean(), "{doc}");
    assert!(doc["data"]["git"]["available"].is_boolean(), "{doc}");
    assert!(doc["data"]["managedVolumes"].is_array(), "{doc}");
    assert!(doc["warnings"].is_array(), "{doc}");
    cli(p, &["doctor", "source", "dst"], 0);
    cli(p, &["volume", "list"], 0);
    cli(p, &["volume", "mount", "deadbeef"], 1);
    cli(
        p,
        &["volume", "mount", "deadbeef", "--home", "missing-reg"],
        1,
    );
    cli(p, &["volume", "mount", "deadbeef", "--bad"], 2);
    cli(p, &["volume", "info", "deadbeef"], 1);
    cli(p, &["volume", "create", "host", "--size", "0GB"], 2);
    cli(
        p,
        &["volume", "create", "host", "--size", "52GB", "--unknown"],
        2,
    );
    assert!(!p.join("host").exists());
    let am_status = cli(p, &["volume", "automount", "status", "deadbeef"], 0);
    assert_eq!(am_status["command"], "volume automount");
    assert_eq!(am_status["data"]["enabled"], false);
    assert_eq!(
        am_status["data"]["taskPath"],
        r"\YuG-Agents-FS\Mount-deadbeef"
    );
    cli(p, &["volume", "automount", "status", "../escape"], 5);
    cli(p, &["volume", "automount", "bad", "deadbeef"], 2);
    cli(p, &["volume", "automount", "enable"], 2);
    cli(p, &["clone", "source", "out", "--threads", "0"], 2);
    cli(p, &["clone", "source", "out"], 4);
    cli(p, &["clone", "source", "SOURCE"], 5);
    cli(p, &["clone", "missing", "dst"], 1);
    let args = ["clone", "source", "dst", "--mode", "auto"];
    let plan = cli(p, &[&args[..], &["--dry-run"]].concat(), 0);
    assert!(!p.join("dst").exists());
    let result = cli(p, &args, 0);
    assert_eq!(result["data"]["actual"], plan["data"]["planned"]);
    assert_eq!(result["data"]["published"], true);
    assert_eq!(plan["data"]["published"], false);
    assert_eq!(result["warnings"].as_array().unwrap().len(), 1);
    cli(p, &args, 3);
    assert_eq!(fs::read(p.join("dst")).unwrap(), b"abc")
}

#[test]
fn workspace_and_baseline_cli_contracts() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    let repo = p.join("repo");
    fs::create_dir(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?} {:?}", args, out);
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.name", "Contract"]);
    run_git(&["config", "user.email", "contract@example.com"]);
    fs::write(repo.join("README.md"), "hello").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-qm", "init"]);

    // 参数错误契约（退出码 2，command 与 error.code 稳定）
    let cases: &[(&[&str], &str)] = &[
        (&["init", "--unknown"], "init"),
        (
            &["workspace", "create", "--mode", "bad"],
            "workspace create",
        ),
        (&["workspace", "list", "--bad"], "workspace list"),
        (&["workspace", "info"], "workspace info"),
        (&["workspace", "remove"], "workspace remove"),
        (&["workspace", "recover", "--bad"], "workspace recover"),
        (&["baseline", "create", "--mode", "bad"], "baseline create"),
        (&["baseline", "list", "--bad"], "baseline list"),
        (&["baseline", "info"], "baseline info"),
        (&["baseline", "remove"], "baseline remove"),
        (&["baseline", "prune", "--keep", "bad"], "baseline prune"),
        (&["baseline", "recover", "--bad"], "baseline recover"),
        (&["baseline", "apply", "--mode", "bad"], "baseline apply"),
        (&["baseline", "apply", "--match", "bad"], "baseline apply"),
        (
            &["baseline", "apply", "--if-missing", "bad"],
            "baseline apply",
        ),
    ];
    for (args, expected_cmd) in cases {
        let v = cli(&repo, args, 2);
        assert_eq!(v["command"], *expected_cmd, "{v}");
        assert_eq!(v["status"], "failed", "{v}");
        assert_eq!(v["error"]["code"], "INVALID_ARGUMENT", "{v}");
    }

    // NTFS 常规目录上的工作空间与基线命令均应返回结构化 JSON 契约（非 ReFS 拒绝退出码 4，或只读/目标缺失按契约返回）
    let init_err = cli(&repo, &["init", "--dry-run"], 4);
    assert_eq!(init_err["command"], "init");
    assert_eq!(init_err["error"]["code"], "CLONE_UNSUPPORTED");

    let ws_create = cli(&repo, &["workspace", "create", "--dry-run"], 4);
    assert_eq!(ws_create["command"], "workspace create");
    assert_eq!(ws_create["error"]["code"], "CLONE_UNSUPPORTED");

    let ws_list = cli(&repo, &["workspace", "list"], 4);
    assert_eq!(ws_list["command"], "workspace list");
    assert_eq!(ws_list["error"]["code"], "CLONE_UNSUPPORTED");

    let ws_info = cli(&repo, &["workspace", "info", "missing-id"], 4);
    assert_eq!(ws_info["command"], "workspace info");
    assert_eq!(ws_info["error"]["code"], "CLONE_UNSUPPORTED");

    let ws_remove = cli(
        &repo,
        &["workspace", "remove", "missing-id", "--dry-run"],
        4,
    );
    assert_eq!(ws_remove["command"], "workspace remove");
    assert_eq!(ws_remove["error"]["code"], "CLONE_UNSUPPORTED");

    let ws_recover = cli(&repo, &["workspace", "recover", "--dry-run"], 4);
    assert_eq!(ws_recover["command"], "workspace recover");
    assert_eq!(ws_recover["error"]["code"], "CLONE_UNSUPPORTED");

    let bl_create = cli(
        &repo,
        &[
            "baseline",
            "create",
            "--task",
            "cargo",
            "--source-stable",
            "--dry-run",
        ],
        4,
    );
    assert_eq!(bl_create["command"], "baseline create");
    assert_eq!(bl_create["error"]["code"], "CLONE_UNSUPPORTED");

    let bl_list = cli(&repo, &["baseline", "list"], 4);
    assert_eq!(bl_list["command"], "baseline list");
    assert_eq!(bl_list["error"]["code"], "CLONE_UNSUPPORTED");

    let bl_info = cli(&repo, &["baseline", "info", "missing-bl"], 4);
    assert_eq!(bl_info["command"], "baseline info");
    assert_eq!(bl_info["error"]["code"], "CLONE_UNSUPPORTED");

    let bl_remove = cli(&repo, &["baseline", "remove", "missing-bl", "--dry-run"], 4);
    assert_eq!(bl_remove["command"], "baseline remove");
    assert_eq!(bl_remove["error"]["code"], "CLONE_UNSUPPORTED");

    let bl_prune = cli(&repo, &["baseline", "prune", "--keep", "1", "--dry-run"], 4);
    assert_eq!(bl_prune["command"], "baseline prune");
    assert_eq!(bl_prune["error"]["code"], "CLONE_UNSUPPORTED");

    let bl_recover = cli(&repo, &["baseline", "recover", "--dry-run"], 4);
    assert_eq!(bl_recover["command"], "baseline recover");
    assert_eq!(bl_recover["error"]["code"], "CLONE_UNSUPPORTED");

    // baseline apply 在主工作树上必须被拒绝（退出码 5，PATH_UNSAFE）
    let bl_apply_main = cli(&repo, &["baseline", "apply", "--dry-run"], 5);
    assert_eq!(bl_apply_main["command"], "baseline apply");
    assert_eq!(bl_apply_main["error"]["code"], "PATH_UNSAFE");
}
