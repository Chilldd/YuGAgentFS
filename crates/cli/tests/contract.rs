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
    cli(p, &["doctor"], 0);
    cli(p, &["doctor", "source", "dst"], 0);
    cli(p, &["volume", "list"], 0);
    cli(p, &["volume", "mount", "deadbeef"], 1);
    cli(p, &["volume", "info", "deadbeef"], 1);
    cli(p, &["volume", "create", "host", "--size", "0GB"], 2);
    assert!(!p.join("host").exists());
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
