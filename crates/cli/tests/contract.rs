use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};
use yugfs_core::dedup::{
    ContentGroupReport, DedupExtent, DedupFailureData, DedupFileInfo, DedupPlan, DedupRootInfo,
    DedupScopeReport, DedupSkip, DedupStrategyInfo, DedupSummary, DedupTimings, DedupVolumeInfo,
    HardlinkAlias, MappingCoverage, PlannedClone, VolumePhysicalEstimate,
};
use yugfs_core::stats::{OperationStats, PersistenceStatus, ReasonCount, StageTimings};
use yugfs_core::{
    Capabilities, Cleanup, CloneMode, Counts, Error, Plan, Probe, Report,
    volume::{
        AutoMount, CapacityIssue, CapacityReport, CapacityRisk, Volume, VolumeRecoverItem,
        VolumeRecoverReport, VolumeRecoveryKind, VolumeStage,
    },
    workspace::{
        Action, Baseline, BaselineApplyReport, BaselineEntry, BaselineInfo, BaselineIntegrityEntry,
        BaselineIntegrityReport, BaselineList, BaselinePruneItem, BaselinePruneReport,
        BaselineRecoverItem, BaselineRecoverReport, BaselineRemoveResult, BaselineStatus,
        BuildFacts, CacheRootSemantics, FactProvenance, HeadPreservation, Initialization,
        LeaseInfo, LeaseList, LeaseReleaseResult, Mode, Project, PrunableWorktree, PruneGitReport,
        RecordError, RecordState, RecoverItem, RecoverReport, RemoveResult, Transfer, UsageState,
        Workspace, WorkspaceInfo, WorkspaceList, WorkspaceStatus,
    },
};

// ---------------------------------------------------------------------------
// 纯 Rust JSON Schema Draft 2020-12 校验器（零新增第三方依赖，严格遵守 --locked）
// ---------------------------------------------------------------------------

fn cli_schema() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/yugfs-cli-v1.schema.json");
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("无法读取正式 CLI Schema ({}): {e}", path.display()));
        serde_json::from_str(&raw).expect("schemas/yugfs-cli-v1.schema.json 必须是合法 JSON")
    })
}

fn resolve_ref<'a>(root: &'a Value, reference: &str) -> Result<&'a Value, String> {
    let pointer = reference
        .strip_prefix('#')
        .ok_or_else(|| format!("仅支持本地 $ref，收到 {reference}"))?;
    if pointer.is_empty() {
        return Ok(root);
    }
    root.pointer(pointer)
        .ok_or_else(|| format!("无法解析 $ref: {reference}"))
}

fn value_matches_type(val: &Value, expected: &str) -> bool {
    match expected {
        "null" => val.is_null(),
        "boolean" => val.is_boolean(),
        "integer" => match val.as_number() {
            Some(n) => n.is_i64() || n.is_u64(),
            None => false,
        },
        "number" => val.is_number(),
        "string" => val.is_string(),
        "array" => val.is_array(),
        "object" => val.is_object(),
        _ => false,
    }
}

fn validate_against(root: &Value, schema: &Value, instance: &Value, path: &str) -> Vec<String> {
    if let Some(b) = schema.as_bool() {
        return if b {
            Vec::new()
        } else {
            vec![format!("{path}: 被 false schema 拒绝")]
        };
    }
    let Some(obj) = schema.as_object() else {
        return vec![format!("{path}: schema 节点不是对象或布尔值")];
    };

    let mut errors = Vec::new();

    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        match resolve_ref(root, ref_str) {
            Ok(target) => errors.extend(validate_against(root, target, instance, path)),
            Err(e) => errors.push(format!("{path}: {e}")),
        }
    }

    if let Some(expected_const) = obj.get("const")
        && instance != expected_const
    {
        errors.push(format!(
            "{path}: 期望常量 {expected_const}，实际为 {instance}"
        ));
    }

    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array)
        && !enum_vals.iter().any(|v| v == instance)
    {
        errors.push(format!(
            "{path}: 值 {instance} 不在枚举集合 {:?} 中",
            enum_vals
        ));
    }

    if let Some(type_val) = obj.get("type") {
        let matched = match type_val {
            Value::String(t) => value_matches_type(instance, t),
            Value::Array(arr) => arr
                .iter()
                .filter_map(Value::as_str)
                .any(|t| value_matches_type(instance, t)),
            _ => false,
        };
        if !matched {
            errors.push(format!("{path}: 期望类型 {type_val}，实际值 {instance}"));
            return errors;
        }
    }

    if let Some(s) = instance.as_str()
        && let Some(min_len) = obj.get("minLength").and_then(Value::as_u64)
        && (s.chars().count() as u64) < min_len
    {
        errors.push(format!("{path}: 字符串长度小于 minLength={min_len}"));
    }

    if let Some(num) = instance.as_f64() {
        if let Some(min) = obj.get("minimum").and_then(Value::as_f64)
            && num < min
        {
            errors.push(format!("{path}: 数值 {num} 小于 minimum={min}"));
        }
        if let Some(max) = obj.get("maximum").and_then(Value::as_f64)
            && num > max
        {
            errors.push(format!("{path}: 数值 {num} 大于 maximum={max}"));
        }
    }

    if let Some(arr) = instance.as_array() {
        if let Some(min_items) = obj.get("minItems").and_then(Value::as_u64)
            && (arr.len() as u64) < min_items
        {
            errors.push(format!(
                "{path}: 数组长度 {} 小于 minItems={min_items}",
                arr.len()
            ));
        }
        if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64)
            && (arr.len() as u64) > max_items
        {
            errors.push(format!(
                "{path}: 数组长度 {} 大于 maxItems={max_items}",
                arr.len()
            ));
        }
        let mut prefix_len = 0usize;
        if let Some(prefix) = obj.get("prefixItems").and_then(Value::as_array) {
            prefix_len = prefix.len();
            for (idx, (sub_schema, item)) in prefix.iter().zip(arr.iter()).enumerate() {
                errors.extend(validate_against(
                    root,
                    sub_schema,
                    item,
                    &format!("{path}[{idx}]"),
                ));
            }
        }
        if let Some(items_schema) = obj.get("items") {
            for (idx, item) in arr.iter().enumerate().skip(prefix_len) {
                errors.extend(validate_against(
                    root,
                    items_schema,
                    item,
                    &format!("{path}[{idx}]"),
                ));
            }
        }
    }

    if let Some(map) = instance.as_object() {
        if let Some(required) = obj.get("required").and_then(Value::as_array) {
            for req in required.iter().filter_map(Value::as_str) {
                if !map.contains_key(req) {
                    errors.push(format!("{path}: 缺少必填字段 `{req}`"));
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        if let Some(props) = props {
            for (k, sub_schema) in props {
                if let Some(val) = map.get(k) {
                    errors.extend(validate_against(
                        root,
                        sub_schema,
                        val,
                        &format!("{path}.{k}"),
                    ));
                }
            }
        }
        if let Some(addl) = obj.get("additionalProperties") {
            for (k, val) in map {
                let declared = props.is_some_and(|p| p.contains_key(k));
                if !declared {
                    match addl {
                        Value::Bool(false) => {
                            errors.push(format!("{path}: 存在未声明的额外字段 `{k}`"));
                        }
                        Value::Bool(true) => {}
                        sub_schema => {
                            errors.extend(validate_against(
                                root,
                                sub_schema,
                                val,
                                &format!("{path}.{k}"),
                            ));
                        }
                    }
                }
            }
        }
    }

    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            errors.extend(validate_against(root, sub, instance, path));
        }
    }

    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        let mut branch_errs = Vec::new();
        let mut ok = false;
        for sub in any_of {
            let e = validate_against(root, sub, instance, path);
            if e.is_empty() {
                ok = true;
                break;
            }
            branch_errs.push(e.join("; "));
        }
        if !ok {
            errors.push(format!(
                "{path}: 未满足 anyOf 任一分支（{}）",
                branch_errs.join(" | ")
            ));
        }
    }

    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let mut matched = 0usize;
        let mut branch_errs = Vec::new();
        for sub in one_of {
            let e = validate_against(root, sub, instance, path);
            if e.is_empty() {
                matched += 1;
            } else {
                branch_errs.push(e.join("; "));
            }
        }
        if matched != 1 {
            errors.push(format!(
                "{path}: 期望恰好满足 oneOf 1 个分支，实际命中 {matched} 个（{}）",
                branch_errs.join(" | ")
            ));
        }
    }

    if let Some(if_schema) = obj.get("if") {
        let cond_ok = validate_against(root, if_schema, instance, path).is_empty();
        if cond_ok {
            if let Some(then_schema) = obj.get("then") {
                errors.extend(validate_against(root, then_schema, instance, path));
            }
        } else if let Some(else_schema) = obj.get("else") {
            errors.extend(validate_against(root, else_schema, instance, path));
        }
    }

    errors
}

fn assert_matches_schema(doc: &Value, context: &str) {
    let schema = cli_schema();
    let errs = validate_against(schema, schema, doc, "$");
    assert!(
        errs.is_empty(),
        "JSON Schema 校验失败 [{context}]:\n{}\n实际 JSON:\n{}",
        errs.join("\n"),
        serde_json::to_string_pretty(doc).unwrap()
    );
}

fn cli(root: &Path, args: &[&str], code: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_yugfs"))
        .current_dir(root)
        .env("YUGFS_HOME", root.join("registry"))
        .args(args)
        .arg("--json")
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "CLI 未输出合法 JSON (args={args:?}, status={:?}): {e}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(output.status.code(), Some(code), "{v}");
    assert_eq!(v["schemaVersion"], 1);
    assert!(!v["operationId"].as_str().unwrap().is_empty());
    assert_eq!(v["success"], code == 0);
    assert_eq!(
        v["status"],
        if code == 0 {
            "completed"
        } else if code == 130 {
            "cancelled"
        } else {
            "failed"
        }
    );
    assert_eq!(v["error"].is_null(), code == 0);
    assert!(v["warnings"].is_array());
    if code != 0 {
        assert!(v["error"]["stage"].is_string() && v["error"]["code"].is_string());
    }
    assert_matches_schema(&v, &format!("cli {:?} (exit {code})", args));
    v
}

#[test]
fn schema_document_declares_all_commands_and_exit_codes() {
    let schema = cli_schema();
    assert_eq!(
        schema["$schema"],
        "https://json-schema.org/draft/2020-12/schema"
    );
    let expected_cmds = [
        "version",
        "init",
        "doctor",
        "clone",
        "dedup",
        "workspace create",
        "workspace derive",
        "workspace apply",
        "workspace stats",
        "workspace settle",
        "workspace list",
        "workspace info",
        "workspace remove",
        "workspace recover",
        "workspace prune-git",
        "workspace lease",
        "snapshot create",
        "snapshot list",
        "snapshot info",
        "snapshot restore",
        "snapshot remove",
        "snapshot prune",
        "snapshot recover",
        "stats",
        "stats summary",
        "stats history",
        "stats dedup",
        "stats versions",
        "stats compare",
        "stats capacity",
        "stats sample",
        "stats status",
        "stats prune",
        "baseline create",
        "baseline list",
        "baseline info",
        "baseline remove",
        "baseline prune",
        "baseline recover",
        "baseline apply",
        "volume list",
        "volume info",
        "volume mount",
        "volume create",
        "volume recover",
        "volume compact-preflight",
        "volume automount",
    ];
    let enum_list: Vec<&str> = schema["$defs"]["CommandName"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(enum_list, expected_cmds);

    for exit_code in ["0", "1", "2", "3", "4", "5", "130"] {
        assert!(
            schema["x-exit-codes"][exit_code].is_object(),
            "缺少退出码 {exit_code} 文档定义"
        );
    }
}

#[test]
fn six_commands() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path();
    fs::write(p.join("source"), "abc").unwrap();

    // 空命令与未知命令错误契约
    let empty_cmd = cli(p, &[], 2);
    assert_eq!(empty_cmd["command"], "");
    assert_eq!(empty_cmd["error"]["code"], "INVALID_ARGUMENT");
    let unknown_cmd = cli(p, &["nonexistent"], 2);
    assert_eq!(unknown_cmd["command"], "nonexistent");
    assert_eq!(unknown_cmd["error"]["code"], "INVALID_ARGUMENT");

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

    // volume recover（空目录、损坏记录与损坏日志均应满足 Schema 并安全报告）
    let rec_home = p.join("recover-home");
    fs::create_dir_all(rec_home.join("journals")).unwrap();
    fs::write(rec_home.join("deadbeef.json"), "{broken json").unwrap();
    fs::write(rec_home.join("journals").join("op-broken.json"), "bad").unwrap();
    let rec_home_str = rec_home.to_string_lossy().to_string();
    let vol_rec_dry = cli(
        p,
        &["volume", "recover", "--dry-run", "--home", &rec_home_str],
        0,
    );
    assert_eq!(vol_rec_dry["command"], "volume recover");
    assert_eq!(vol_rec_dry["data"]["dryRun"], true);
    assert!(vol_rec_dry["data"]["manualRequired"].as_u64().unwrap() >= 2);
    let vol_rec_live = cli(p, &["volume", "recover", "--home", &rec_home_str], 0);
    assert_eq!(vol_rec_live["data"]["dryRun"], false);
    assert!(vol_rec_live["data"]["manualRequired"].as_u64().unwrap() >= 2);
    cli(p, &["volume", "recover", "--bad"], 2);
    cli(p, &["volume", "recover", "../escape"], 5);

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
    let clone_fail = cli(p, &["clone", "source", "out"], 4);
    assert_eq!(clone_fail["data"]["requestedMode"], "clone");
    assert!(clone_fail["data"]["actualMode"].is_null());
    cli(p, &["clone", "source", "SOURCE"], 5);
    cli(p, &["clone", "missing", "dst"], 1);
    let args = ["clone", "source", "dst", "--mode", "auto"];
    let plan = cli(p, &[&args[..], &["--dry-run"]].concat(), 0);
    assert_eq!(plan["data"]["requestedMode"], "auto");
    assert_eq!(plan["data"]["actualMode"], "copy");
    assert!(!p.join("dst").exists());
    let result = cli(p, &args, 0);
    assert_eq!(result["data"]["requestedMode"], "auto");
    assert_eq!(result["data"]["actualMode"], "copy");
    assert_eq!(result["data"]["actual"], plan["data"]["planned"]);
    assert_eq!(result["data"]["published"], true);
    assert_eq!(plan["data"]["published"], false);
    assert_eq!(result["warnings"].as_array().unwrap().len(), 1);
    cli(p, &args, 3);
    assert_eq!(fs::read(p.join("dst")).unwrap(), b"abc");

    // 显式 --mode copy
    let copy_res = cli(p, &["clone", "source", "dst-copy", "--mode", "copy"], 0);
    assert_eq!(copy_res["data"]["requestedMode"], "copy");
    assert_eq!(copy_res["data"]["actualMode"], "copy");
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
        (&["workspace", "prune-git"], "workspace prune-git"),
        (
            &["workspace", "prune-git", "--unknown"],
            "workspace prune-git",
        ),
        (&["workspace", "lease", "bad"], "workspace lease"),
        (&["workspace", "lease", "acquire"], "workspace lease"),
        (&["workspace", "lease", "release"], "workspace lease"),
        (&["workspace", "lease", "list"], "workspace lease"),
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

    // workspace prune-git 在普通 NTFS Git 仓库即可真机执行（Dry-Run 与 --yes）
    let prune_dry = cli(&repo, &["workspace", "prune-git", "--dry-run"], 0);
    assert_eq!(prune_dry["command"], "workspace prune-git");
    assert_eq!(prune_dry["data"]["dryRun"], true);
    assert_eq!(prune_dry["data"]["pruned"], false);

    let prune_yes = cli(&repo, &["workspace", "prune-git", "--yes"], 0);
    assert_eq!(prune_yes["command"], "workspace prune-git");
    assert_eq!(prune_yes["data"]["dryRun"], false);
    assert_eq!(prune_yes["data"]["pruned"], true);

    // dedup 只读规划：参数错误、互斥、禁用选项与任意路径拒绝均为退出码 2。
    let dedup_cases: &[(&[&str], &str)] = &[
        (&["dedup", "--threads", "0"], "去重线程数"),
        #[cfg(not(feature = "experimental-hybrid"))]
        (&["dedup", "--mode", "hybrid-64k"], "未开放混合模式"),
        (
            &["dedup", "--mode", "whole-file", "--mode", "whole-file"],
            "--mode 只能指定一次",
        ),
        (&["dedup", "--threads", "33"], "去重线程数"),
        (&["dedup", "--no-index", "--rebuild-index"], "索引选项互斥"),
        (&["dedup", "--read-budget-bytes", "-1"], "用法"),
        (
            &["dedup", "--project", "demo", "--workspace", "ws-1"],
            "参数冲突",
        ),
        (
            &["dedup", "--project", "demo", "--project", "other"],
            "--project 只能指定一次",
        ),
        (&["dedup", "--execute", "--offline"], "执行需明确指定范围"),
        (
            &[
                "dedup",
                "--project",
                "demo",
                "--dry-run",
                "--execute",
                "--offline",
            ],
            "执行需明确指定范围",
        ),
        (
            &["dedup", "--project", "demo", "--execute"],
            "执行需明确指定范围",
        ),
        (
            &["dedup", "--project", "demo", "--offline"],
            "执行需明确指定范围",
        ),
        (
            &["dedup", "--project", "demo", "--mode", "hybrid"],
            "未开放混合模式",
        ),
        (
            &["dedup", "--project", "demo", ".\\candidate"],
            "不接受位置参数路径",
        ),
        (
            &["dedup", "--project", "demo", "--dry-run", "--unknown"],
            "未知参数",
        ),
    ];
    for (args, expected_message) in dedup_cases {
        let v = cli(&repo, args, 2);
        assert_eq!(v["command"], "dedup", "{v}");
        assert_eq!(v["error"]["code"], "INVALID_ARGUMENT", "{v}");
        let msg = v["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains(expected_message), "{args:?} -> {msg}");
    }

    // 裸命令与仅 --dry-run 在当前卷/目录无法唯一确定受管工作空间时明确拒绝（结构化失败，data 为 null）。
    for args in [&["dedup"][..], &["dedup", "--dry-run"][..]] {
        let dedup_unscoped = cli(&repo, args, 1);
        assert_eq!(dedup_unscoped["command"], "dedup");
        assert_eq!(
            dedup_unscoped["error"]["code"], "WORKSPACE_NOT_FOUND",
            "{dedup_unscoped}"
        );
        assert!(dedup_unscoped["data"].is_null(), "{dedup_unscoped}");
    }

    // 显式工作空间选择器在当前卷未初始化管理根时返回结构化「未找到」（退出码 1）。
    let dedup_default = cli(&repo, &["dedup", "--workspace", "ws-1", "--dry-run"], 1);
    assert_eq!(dedup_default["command"], "dedup");
    assert_eq!(dedup_default["error"]["code"], "WORKSPACE_NOT_FOUND");

    // 未初始化管理根时显式项目键返回结构化「未找到」（退出码 1）。
    let dedup_project = cli(&repo, &["dedup", "--project", "demo", "--dry-run"], 1);
    assert_eq!(dedup_project["command"], "dedup");
    assert_eq!(dedup_project["error"]["code"], "WORKSPACE_NOT_FOUND");

    // NTFS 常规目录上的工作空间与基线命令均应返回结构化 JSON 契约（非 ReFS 拒绝退出码 4）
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

    let ws_lease_list = cli(&repo, &["workspace", "lease", "list", "missing-id"], 4);
    assert_eq!(ws_lease_list["command"], "workspace lease");
    assert_eq!(ws_lease_list["error"]["code"], "CLONE_UNSUPPORTED");

    let ws_lease_acq = cli(
        &repo,
        &[
            "workspace",
            "lease",
            "acquire",
            "missing-id",
            "--holder",
            "ci",
            "--purpose",
            "test",
        ],
        4,
    );
    assert_eq!(ws_lease_acq["command"], "workspace lease");
    assert_eq!(ws_lease_acq["error"]["code"], "CLONE_UNSUPPORTED");

    let ws_lease_rel = cli(
        &repo,
        &["workspace", "lease", "release", "missing-id", "lease-1"],
        4,
    );
    assert_eq!(ws_lease_rel["command"], "workspace lease");
    assert_eq!(ws_lease_rel["error"]["code"], "CLONE_UNSUPPORTED");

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

// ---------------------------------------------------------------------------
// 全量核心结构体契约对齐测试：直接序列化真实 yugfs_core 类型并对照正式 JSON Schema 校验
// 覆盖 ReFS 专有成功载荷、部分成功载荷、取消（exit=130）与 Recovery 场景，杜绝代码与 Schema 漂移
// ---------------------------------------------------------------------------

fn envelope_ok(command: &str, data: Value) -> Value {
    let warnings = data
        .get("warnings")
        .or_else(|| data.get("workspace").and_then(|w| w.get("warnings")))
        .or_else(|| data.get("baseline").and_then(|b| b.get("warnings")))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let op_id = data
        .get("operationId")
        .and_then(Value::as_str)
        .unwrap_or("op-contract-1")
        .to_string();
    json!({
        "schemaVersion": 1,
        "operationId": op_id,
        "command": command,
        "success": true,
        "status": "completed",
        "data": data,
        "error": Value::Null,
        "warnings": warnings,
    })
}

fn envelope_err(command: &str, err: &Error, data: Value) -> Value {
    let status = if err.exit_code() == 130 {
        "cancelled"
    } else {
        "failed"
    };
    let warnings = data
        .get("warnings")
        .or_else(|| data.get("workspace").and_then(|w| w.get("warnings")))
        .or_else(|| data.get("baseline").and_then(|b| b.get("warnings")))
        .cloned()
        .unwrap_or_else(|| json!([]));
    json!({
        "schemaVersion": 1,
        "operationId": "op-contract-err",
        "command": command,
        "success": false,
        "status": status,
        "data": data,
        "error": err,
        "warnings": warnings,
    })
}

fn sample_caps() -> Capabilities {
    Capabilities {
        volume: r"\\?\Volume{11111111-2222-3333-4444-555555555555}\".into(),
        file_system: "ReFS".into(),
        cluster_bytes: 4096,
        block_refcounting: true,
        free_bytes: Some(80 << 30),
    }
}

fn sample_plan() -> Plan {
    Plan {
        probe: Probe {
            source: sample_caps(),
            destination: sample_caps(),
            same_volume: true,
            source_type: "directory",
            clone_verified: Some(true),
            clone_unavailable: None,
        },
        requested_mode: CloneMode::Auto,
        actual_mode: Some(CloneMode::Clone),
        backend: "refs",
        published: true,
        scan_complete: true,
        discovered: 10,
        directories: 2,
        planned: Counts {
            cloned: 10,
            logical_bytes: 40960,
            cloned_bytes: 40960,
            ..Default::default()
        },
        blockers: vec![],
        warnings: vec![],
        scan_ms: 4,
        plan_bytes: 2048,
    }
}

fn sample_init() -> Initialization {
    Initialization {
        volume: sample_caps().volume,
        root: PathBuf::from(r"R:\.yug"),
        needs_init: false,
        initialized: true,
    }
}

fn sample_lease() -> LeaseInfo {
    LeaseInfo {
        lease_id: "lease-1".into(),
        workspace_id: "ws-1".into(),
        holder: "agent-worker".into(),
        purpose: "build".into(),
        pid: 4242,
        acquired_at_ms: 1_700_000_000_000,
        active: true,
        lock_backed: true,
    }
}

fn sample_workspace_info() -> WorkspaceInfo {
    WorkspaceInfo {
        workspace_id: "ws-1".into(),
        name: "feat-demo".into(),
        path: PathBuf::from(r"R:\.yug\workspaces\demo\feat-demo"),
        project: Some("demo-1234".into()),
        repo: PathBuf::from(r"R:\projects\demo"),
        main_repo: Some(PathBuf::from(r"R:\projects\demo")),
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        branch: Some("feat/demo".into()),
        branch_created: true,
        requested_mode: Some(Mode::Lightweight),
        actual_mode: Some(Mode::Lightweight),
        clone_supported: Some(true),
        clone_verified: Some(true),
        cloned_bytes: 40960,
        copied_bytes: 0,
        baseline_id: Some("bl-1".into()),
        is_git_repo: true,
        derive_source: None,
        snapshot_id: None,
        source_path: None,
        stats_summary: None,
        record_state: Some(RecordState::Ready),
        status: WorkspaceStatus::Ready,
        usage_state: UsageState::Idle,
        active: false,
        active_leases: vec![sample_lease()],
        active_build_detected: Some(false),
        directory_exists: true,
        identity_matched: true,
        git_registered: true,
        git_locked: false,
        git_prunable: false,
        dirty: Some(false),
        tracked_modified_count: 0,
        untracked_count: 0,
        unknown_ignored_count: 0,
        unknown_ignored_sample: vec![],
        managed_cache_paths: vec!["target".into()],
        detached_head: false,
        detached_commit_saved: None,
        head_preservation: HeadPreservation::OnBranch,
        actual_head: Some("0123456789abcdef0123456789abcdef01234567".into()),
        actual_branch: Some("feat/demo".into()),
        directory_created: true,
        workspace_created: true,
        source_ready: true,
        cache_complete: true,
        recoverable: false,
        created_at_ms: Some(1_700_000_000_000),
        updated_at_ms: Some(1_700_000_001_000),
        last_error: Some(RecordError {
            code: "IO_ERROR".into(),
            stage: "transfer".into(),
            message: "历史重试已恢复".into(),
        }),
        warnings: vec![],
    }
}

fn sample_build_facts() -> BuildFacts {
    let mut lock_files = BTreeMap::new();
    lock_files.insert("Cargo.lock".into(), "deadbeef".into());
    let mut cache_semantics = BTreeMap::new();
    cache_semantics.insert("target".into(), CacheRootSemantics::BuildArtifacts);
    BuildFacts {
        os: "windows".into(),
        arch: "x86_64".into(),
        source_commit: Some("0123456789abcdef".into()),
        stack: Some("cargo".into()),
        tool: Some("cargo".into()),
        tool_version: Some("1.86.0".into()),
        tool_version_source: FactProvenance::Declared,
        toolchain_fingerprint: Some("fp-1".into()),
        lock_files,
        dependency_fingerprint: Some("dep-1".into()),
        config_digest: Some("cfg-1".into()),
        workspace_config_digest: Some("ws-cfg-1".into()),
        workspace_config_files: BTreeMap::new(),
        build_configuration: Some("debug".into()),
        build_target: Some("x86_64-pc-windows-msvc".into()),
        cache_profile: Some("rust".into()),
        cache_semantics,
        key_env_vars: BTreeMap::new(),
        env_fingerprint: None,
        command: vec!["cargo".into(), "check".into()],
        command_source: FactProvenance::Declared,
        outputs: vec!["target".into()],
    }
}

fn sample_baseline_entry() -> BaselineEntry {
    // 通过真实 BaselineEntry Deserialize + Serialize 往返，保证与内部 pub(crate) 字段布局严格一致
    serde_json::from_value(json!({
        "tasks": ["cargo"],
        "path": "target",
        "id": [12345, [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16]],
        "signature": "sig-sha256",
        "contentDigest": "digest-sha256",
        "fileCount": 12,
        "logicalBytes": 40960,
        "clonedBytes": 40960,
        "writtenBytes": 0,
        "workspaceJunctions": [["node_modules/.pnpm", ".pnpm"]]
    }))
    .unwrap()
}

fn sample_baseline_info() -> BaselineInfo {
    let mut build_facts = BTreeMap::new();
    build_facts.insert("cargo".into(), sample_build_facts());
    BaselineInfo {
        baseline_id: "bl-1".into(),
        name: "base-demo".into(),
        path: PathBuf::from(r"R:\.yug\baselines\demo\bl-1"),
        project: "demo-1234".into(),
        repo: PathBuf::from(r"R:\projects\demo"),
        main_repo: PathBuf::from(r"R:\projects\demo"),
        commit: "0123456789abcdef0123456789abcdef01234567".into(),
        tasks: vec!["cargo".into()],
        requested_mode: Some(Mode::Lightweight),
        actual_mode: Some(Mode::Lightweight),
        record_state: RecordState::Ready,
        status: BaselineStatus::Ready,
        active: false,
        directory_exists: true,
        identity_matched: true,
        entries_intact: true,
        integrity_verified: Some(true),
        integrity: Some(BaselineIntegrityReport {
            baseline_id: "bl-1".into(),
            intact: true,
            legacy_digest_missing: false,
            entries: vec![BaselineIntegrityEntry {
                path: "target".into(),
                ok: true,
                identity_matched: true,
                content_verified: true,
                expected_digest: Some("digest-sha256".into()),
                actual_digest: Some("digest-sha256".into()),
                expected_file_count: Some(12),
                actual_file_count: Some(12),
                reason: None,
            }],
            warnings: vec![],
        }),
        readonly_protected: true,
        immutability_mode: Some("logical-immutable+readonly-attribute+sha256-manifest".into()),
        source_stability_note: Some("note".into()),
        entries: vec![sample_baseline_entry()],
        build_facts,
        total_logical_bytes: 40960,
        total_cloned_bytes: 40960,
        total_written_bytes: 0,
        prunable: false,
        created_at_ms: Some(1_700_000_000_000),
        updated_at_ms: Some(1_700_000_001_000),
        last_error: None,
        warnings: vec![],
    }
}

#[test]
fn all_core_serializable_payloads_match_formal_schema() {
    // 1. init
    assert_matches_schema(&envelope_ok("init", json!(sample_init())), "init");

    // 2. workspace create / list / info / remove / recover / prune-git / lease
    let ws = Workspace {
        workspace_id: "ws-1".into(),
        name: "feat-demo".into(),
        path: PathBuf::from(r"R:\.yug\workspaces\demo\feat-demo"),
        project: "demo-1234".into(),
        repo: PathBuf::from(r"R:\projects\demo"),
        commit: "0123456789abcdef".into(),
        branch: Some("feat/demo".into()),
        management: sample_init(),
        requested_mode: Mode::Auto,
        actual_mode: Mode::Lightweight,
        clone_supported: true,
        clone_verified: Some(true),
        cloned_bytes: 40960,
        copied_bytes: 0,
        baseline_id: Some("bl-1".into()),
        projects: vec![Project {
            id: "cargo".into(),
            root: ".".into(),
            kind: "cargo".into(),
            evidence: "Cargo.toml".into(),
            frameworks: vec![],
        }],
        tasks: vec!["cargo".into()],
        transfers: Vec::<Transfer>::new(),
        next_actions: vec![Action {
            task: "cargo".into(),
            directory: ".".into(),
            kind: "command",
            command: vec!["cargo".into(), "check".into()],
            reason: "需要增量验证".into(),
        }],
        warnings: vec![],
        directory_created: true,
        workspace_created: true,
        preparation_required: false,
        source_ready: true,
        cache_complete: true,
    };
    assert_matches_schema(
        &envelope_ok("workspace create", json!(ws)),
        "workspace create (legacy compat)",
    );

    let derive_rep = yugfs_core::workspace::DeriveReport {
        workspace_id: "ws-derive-1".into(),
        name: "agent-a".into(),
        path: PathBuf::from(r"R:\.yug\workspaces\demo\agent-a"),
        project: "demo-1234".into(),
        source_path: PathBuf::from(r"R:\projects\demo"),
        is_git_repo: true,
        commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
        branch: None,
        derive_source: "ref",
        snapshot_id: None,
        management: sample_init(),
        dry_run: false,
        directory_created: true,
        workspace_created: true,
        source_ready: true,
        requested_mode: Mode::Lightweight,
        actual_mode: "no-block-clone",
        clone_supported: true,
        clone_verified: Some(false),
        cloned_bytes: 0,
        copied_bytes: 0,
        git_cow_files: 1,
        inherited_entries: vec![],
        stats: yugfs_core::stats::OperationStats {
            source_path: Some(PathBuf::from(r"R:\projects\demo")),
            target_path: Some(PathBuf::from(r"R:\.yug\workspaces\demo\agent-a")),
            workspace_id: Some("ws-derive-1".into()),
            requested_strategy: "generic-cow-ref".into(),
            actual_strategy: "generic-cow-ref".into(),
            scanned_files: 1,
            counts: Counts::default(),
            timings: yugfs_core::stats::StageTimings {
                total_ms: 42,
                scan_ms: 5,
                git_ms: 25,
                storage_ms: 10,
                verify_ms: 2,
            },
            skip_reasons: vec![],
            fallback_reasons: vec![],
        },
        warnings: vec![],
    };
    assert_matches_schema(
        &envelope_ok("workspace create", json!(derive_rep)),
        "workspace create (default lightweight derive)",
    );
    assert_matches_schema(
        &envelope_ok("workspace derive", json!(derive_rep)),
        "workspace derive",
    );

    let ext_apply_rep = yugfs_core::workspace::ExternalApplyReport {
        operation_id: "op-apply-1".into(),
        worktree: PathBuf::from(r"R:\ext\wt"),
        requested_worktree: PathBuf::from(r"R:\ext\wt"),
        source_kind: "source",
        snapshot_id: None,
        dry_run: false,
        clone_supported: true,
        clone_verified: Some(true),
        cloned_bytes: 65536,
        copied_bytes: 128,
        applied_entries: vec!["out/app.bin".into()],
        stats: derive_rep.stats.clone(),
        warnings: vec![],
    };
    assert_matches_schema(
        &envelope_ok("workspace apply", json!(ext_apply_rep)),
        "workspace apply",
    );

    let ws_stats = json!({
        "workspaceId": "ws-1",
        "name": "feat-demo",
        "path": r"R:\.yug\workspaces\demo\feat-demo",
        "status": "ready",
        "requestedMode": "lightweight",
        "actualMode": "lightweight",
        "cloneSupported": true,
        "cloneVerified": true,
        "clonedBytes": 40960,
        "copiedBytes": 0,
        "operationStats": null,
        "deep": null,
    });
    assert_matches_schema(&envelope_ok("workspace stats", ws_stats), "workspace stats");

    let ws_list = WorkspaceList {
        management: Some(sample_init()),
        project: Some("demo-1234".into()),
        workspaces: vec![sample_workspace_info()],
        errors: vec![],
    };
    assert_matches_schema(
        &envelope_ok("workspace list", json!(ws_list)),
        "workspace list",
    );
    assert_matches_schema(
        &envelope_ok("workspace info", json!(sample_workspace_info())),
        "workspace info",
    );

    let ws_remove = RemoveResult {
        workspace: sample_workspace_info(),
        dry_run: false,
        directory_removed: true,
        git_unregistered: true,
        branch_deleted: Some("feat/demo".into()),
        record_removed: true,
        warnings: vec![],
    };
    assert_matches_schema(
        &envelope_ok("workspace remove", json!(ws_remove)),
        "workspace remove",
    );

    let ws_recover = RecoverReport {
        management: Some(sample_init()),
        project: Some("demo-1234".into()),
        dry_run: false,
        scanned: 1,
        recovered: 1,
        skipped: 0,
        failed: 0,
        items: vec![RecoverItem {
            workspace_id: "ws-1".into(),
            name: "feat-demo".into(),
            path: PathBuf::from(r"R:\.yug\workspaces\demo\feat-demo"),
            status: WorkspaceStatus::Incomplete,
            action: "recovered",
            directory_removed: true,
            git_unregistered: true,
            branch_deleted: None,
            record_removed: true,
            reason: Some("清理中断残留".into()),
            warnings: vec![],
            error: None,
        }],
        errors: vec![],
        warnings: vec![],
    };
    assert_matches_schema(
        &envelope_ok("workspace recover", json!(ws_recover)),
        "workspace recover",
    );

    let prune_git = PruneGitReport {
        repo: PathBuf::from(r"R:\projects\demo"),
        dry_run: true,
        pruned: false,
        candidates: vec![PrunableWorktree {
            path: PathBuf::from(r"R:\.yug\workspaces\demo\stale"),
            locked: false,
            lock_reason: None,
            prune_reason: Some("gitdir file points to non-existent location".into()),
            managed_by_yugfs: true,
        }],
        git_output: vec!["Removing worktrees/stale".into()],
        warnings: vec![],
    };
    assert_matches_schema(
        &envelope_ok("workspace prune-git", json!(prune_git)),
        "workspace prune-git",
    );

    assert_matches_schema(
        &envelope_ok("workspace lease", json!(sample_lease())),
        "workspace lease acquire",
    );
    assert_matches_schema(
        &envelope_ok(
            "workspace lease",
            json!(LeaseReleaseResult {
                workspace_id: "ws-1".into(),
                lease_id: "lease-1".into(),
                released: true,
            }),
        ),
        "workspace lease release",
    );
    assert_matches_schema(
        &envelope_ok(
            "workspace lease",
            json!(LeaseList {
                workspace_id: "ws-1".into(),
                leases: vec![sample_lease()],
            }),
        ),
        "workspace lease list",
    );

    // 3. baseline create / list / info / remove / prune / recover / apply
    let mut build_facts = BTreeMap::new();
    build_facts.insert("cargo".into(), sample_build_facts());
    let bl = Baseline {
        baseline_id: "bl-1".into(),
        name: "base-demo".into(),
        path: PathBuf::from(r"R:\.yug\baselines\demo\bl-1"),
        project: "demo-1234".into(),
        repo: PathBuf::from(r"R:\projects\demo"),
        commit: "0123456789abcdef".into(),
        management: sample_init(),
        requested_mode: Mode::Auto,
        actual_mode: Mode::Lightweight,
        projects: vec![],
        tasks: vec!["cargo".into()],
        transfers: vec![],
        entries: vec![sample_baseline_entry()],
        build_facts,
        readonly_protected: true,
        immutability_mode: "logical-immutable+readonly-attribute+sha256-manifest",
        source_stability_note: "note",
        warnings: vec![],
        directory_created: true,
        ready: true,
    };
    assert_matches_schema(
        &envelope_ok("baseline create", json!(bl)),
        "baseline create",
    );
    assert_matches_schema(
        &envelope_ok(
            "baseline list",
            json!(BaselineList {
                management: Some(sample_init()),
                project: Some("demo-1234".into()),
                baselines: vec![sample_baseline_info()],
                errors: vec![],
            }),
        ),
        "baseline list",
    );
    assert_matches_schema(
        &envelope_ok("baseline info", json!(sample_baseline_info())),
        "baseline info",
    );
    assert_matches_schema(
        &envelope_ok(
            "baseline remove",
            json!(BaselineRemoveResult {
                baseline: sample_baseline_info(),
                dry_run: true,
                directory_removed: false,
                record_removed: false,
                warnings: vec![],
            }),
        ),
        "baseline remove",
    );
    assert_matches_schema(
        &envelope_ok(
            "baseline prune",
            json!(BaselinePruneReport {
                management: Some(sample_init()),
                project: Some("demo-1234".into()),
                dry_run: false,
                keep: Some(2),
                scanned: 3,
                removed: 1,
                skipped: 2,
                failed: 0,
                items: vec![BaselinePruneItem {
                    baseline_id: "bl-old".into(),
                    name: "old".into(),
                    path: PathBuf::from(r"R:\.yug\baselines\demo\bl-old"),
                    status: BaselineStatus::Ready,
                    action: "removed",
                    directory_removed: true,
                    record_removed: true,
                    reason: None,
                    warnings: vec![],
                    error: None,
                }],
                errors: vec![],
                warnings: vec![],
            }),
        ),
        "baseline prune",
    );
    assert_matches_schema(
        &envelope_ok(
            "baseline recover",
            json!(BaselineRecoverReport {
                management: Some(sample_init()),
                project: Some("demo-1234".into()),
                dry_run: false,
                scanned: 1,
                recovered: 1,
                skipped: 0,
                failed: 0,
                items: vec![BaselineRecoverItem {
                    baseline_id: "bl-broken".into(),
                    name: "broken".into(),
                    path: PathBuf::from(r"R:\.yug\baselines\demo\bl-broken"),
                    status: BaselineStatus::Incomplete,
                    action: "recovered",
                    reason: Some("清理未完成基线".into()),
                    directory_removed: true,
                    record_removed: true,
                    warnings: vec![],
                    error: None,
                }],
                errors: vec![],
                warnings: vec![],
            }),
        ),
        "baseline recover",
    );
    assert_matches_schema(
        &envelope_ok(
            "baseline apply",
            json!(BaselineApplyReport {
                operation_id: "op-apply-1".into(),
                outcome: "applied",
                reason: None,
                repo: PathBuf::from(r"R:\projects\demo"),
                project: "demo-1234".into(),
                worktree: PathBuf::from(r"R:\wt-1"),
                requested_worktree: PathBuf::from(r"C:\wt-link"),
                commit: "0123456789abcdef".into(),
                baseline_id: Some("bl-1".into()),
                baseline_commit: Some("0123456789abcdef".into()),
                matched_mode: Some("exact"),
                requested_mode: Mode::Auto,
                actual_mode: Mode::Lightweight,
                management: sample_init(),
                cache_complete: true,
                preparation_required: false,
                projects: vec![],
                tasks: vec!["cargo".into()],
                transfers: vec![],
                next_actions: vec![],
                warnings: vec![],
            }),
        ),
        "baseline apply",
    );

    // 4. volume info / mount / create / recover
    let managed_vol = Volume {
        volume_id: "vol-1".into(),
        managed: true,
        mounted: true,
        mounts: vec![r"D:\YuG\yugfs.volume".into()],
        capabilities: Some(sample_caps()),
        image: Some(PathBuf::from(r"D:\YuG\storage.vhdx")),
        virtual_bytes: Some(52 << 30),
        volume_used_bytes: Some(2 << 30),
        image_length: Some(52 << 30),
        host_allocated_bytes: Some(4 << 30),
        host_free_bytes: Some(120 << 30),
        image_sparse: Some(false),
        is_physical_dev_drive: false,
        virtual_disk_id: Some("{aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}".into()),
        volume_guid: sample_caps().volume,
        auto_mount: Some(AutoMount {
            volume_id: "vol-1".into(),
            enabled: true,
            task_path: r"\YuG-Agents-FS\Mount-vol-1".into(),
            trigger: Some("boot".into()),
            run_as: Some(r"NT AUTHORITY\SYSTEM".into()),
            executable: Some(PathBuf::from(r"C:\bin\yugfs.exe")),
            executable_exists: Some(true),
            arguments: Some("volume mount vol-1".into()),
            registry: Some(PathBuf::from(r"C:\reg")),
            state: Some("Ready".into()),
            last_task_result: Some(0),
        }),
    };
    for cmd in ["volume info", "volume mount", "volume create"] {
        assert_matches_schema(&envelope_ok(cmd, json!(managed_vol)), cmd);
    }

    let vol_recover = VolumeRecoverReport {
        dry_run: false,
        scanned: 1,
        recovered: 1,
        manual_required: 0,
        skipped: 0,
        failed: 0,
        items: vec![VolumeRecoverItem {
            volume_id: Some("vol-1".into()),
            operation_id: Some("op-vol-1".into()),
            host_root: Some(PathBuf::from(r"D:\YuG")),
            vhdx_path: Some(PathBuf::from(r"D:\YuG\storage.vhdx")),
            mount_path: Some(PathBuf::from(r"D:\YuG\yugfs.volume")),
            volume_guid: Some(sample_caps().volume),
            kind: VolumeRecoveryKind::MountedUnregistered,
            action: "recovered",
            stage: Some(VolumeStage::Validating),
            reason: "已补齐登记".into(),
            suggestion: "无需操作".into(),
            record_written: true,
            journal_removed: true,
            error: None,
        }],
        errors: vec![],
        warnings: vec![],
    };
    assert_matches_schema(
        &envelope_ok("volume recover", json!(vol_recover)),
        "volume recover (recovered)",
    );

    // 5. 部分成功、容量阻断、篡改校验、建卷失败与用户取消（status = "cancelled", exit = 130）场景
    let partial_remove_err =
        Error::new("GIT_ERROR", "remove", "工作空间已移除，但删除本地分支失败");
    let partial_remove_data = RemoveResult {
        workspace: sample_workspace_info(),
        dry_run: false,
        directory_removed: true,
        git_unregistered: true,
        branch_deleted: None,
        record_removed: true,
        warnings: vec!["分支删除失败".into()],
    };
    assert_matches_schema(
        &envelope_err(
            "workspace remove",
            &partial_remove_err,
            json!(partial_remove_data),
        ),
        "partial failure: workspace remove",
    );

    let partial_recover_err = Error::new("RECOVER_PARTIAL_FAILURE", "recover", "1 项恢复失败");
    let partial_recover_report = RecoverReport {
        management: Some(sample_init()),
        project: Some("demo-1234".into()),
        dry_run: false,
        scanned: 2,
        recovered: 1,
        skipped: 0,
        failed: 1,
        items: vec![RecoverItem {
            workspace_id: "ws-fail".into(),
            name: "ws-fail".into(),
            path: PathBuf::from(r"R:\.yug\workspaces\demo\ws-fail"),
            status: WorkspaceStatus::Incomplete,
            action: "failed",
            directory_removed: false,
            git_unregistered: false,
            branch_deleted: None,
            record_removed: false,
            reason: Some("文件占用".into()),
            warnings: vec![],
            error: Some(Error::new("FILE_IN_USE", "recover", "占用")),
        }],
        errors: vec![Error::new("FILE_IN_USE", "recover", "占用")],
        warnings: vec![],
    };
    assert_matches_schema(
        &envelope_err(
            "workspace recover",
            &partial_recover_err,
            json!(partial_recover_report),
        ),
        "partial failure: workspace recover",
    );

    let partial_ws_create_err = Error::new("IO_ERROR", "transfer", "缓存传输中断");
    assert_matches_schema(
        &envelope_err(
            "workspace create",
            &partial_ws_create_err,
            json!({ "workspace": ws, "failure": sample_plan() }),
        ),
        "partial failure: workspace create",
    );

    let partial_bl_create_err = Error::new("IO_ERROR", "transfer", "基线冻结中断");
    assert_matches_schema(
        &envelope_err(
            "baseline create",
            &partial_bl_create_err,
            json!({ "baseline": bl, "failure": Value::Null }),
        ),
        "partial failure: baseline create",
    );

    let cap_err = Error::new("DISK_FULL", "preflight", "宿主 NTFS 空间不足");
    let cap_report = CapacityReport {
        path: Some(PathBuf::from(r"D:\YuG")),
        volume_id: Some("vol-1".into()),
        volume_guid: Some(sample_caps().volume),
        managed: true,
        required_bytes: 5 << 30,
        volume_free_bytes: Some(100 << 30),
        volume_used_bytes: Some(20 << 30),
        host_free_bytes: Some(500 << 20),
        virtual_bytes: Some(120 << 30),
        image_length: Some(120 << 30),
        host_allocated_bytes: Some(25 << 30),
        image_sparse: Some(false),
        is_physical_dev_drive: false,
        reclaimable_estimate_bytes: Some(5 << 30),
        bloat_ratio: Some(1.25),
        vhdx_bloated: false,
        risk: CapacityRisk::Blocked,
        blocked: true,
        issues: vec![CapacityIssue {
            severity: CapacityRisk::Blocked,
            code: "HOST_SPACE_INSUFFICIENT".into(),
            message: "宿主剩余空间不足".into(),
            suggestion: "清理宿主空间".into(),
        }],
        warnings: vec!["宿主剩余空间不足".into()],
        suggestions: vec!["清理宿主空间".into()],
    };
    assert_matches_schema(
        &envelope_err("volume create", &cap_err, json!(cap_report)),
        "capacity failure: volume create",
    );

    let vol_fail_err = Error::new("ACCESS_DENIED", "preflight", "需要管理员令牌");
    assert_matches_schema(
        &envelope_err(
            "volume mount",
            &vol_fail_err,
            json!({
                "volumeId": "vol-1",
                "stage": "preflight",
                "completed": [],
                "image": r"D:\YuG\storage.vhdx",
                "mount": r"D:\YuG\yugfs.volume"
            }),
        ),
        "volume mount failure data",
    );

    let cancel_err = Error::new("CANCELLED", "transfer", "操作已取消");
    assert_eq!(cancel_err.exit_code(), 130);
    let cancelled_report = Report {
        operation_id: "op-cancel-1".into(),
        plan: Plan {
            published: false,
            ..sample_plan()
        },
        actual: Counts {
            unfinished: 10,
            ..Default::default()
        },
        cleanup: Cleanup {
            attempted: true,
            errors: vec![],
            residual: None,
        },
        workers: 2,
        first_item_ms: Some(1),
        transfer_ms: 5,
        total_ms: 9,
    };
    let cancelled_env = envelope_err("clone", &cancel_err, json!(cancelled_report));
    assert_eq!(cancelled_env["status"], "cancelled");
    assert_matches_schema(&cancelled_env, "cancelled clone");

    // dedup 只读整文件规划（Phase 1A）成功与取消诊断载荷
    let dedup_plan = sample_dedup_plan();
    let dedup_env = envelope_ok("dedup", json!(dedup_plan));
    assert_matches_schema(&dedup_env, "dedup plan");
    let mut executed = dedup_plan;
    executed.execute = true;
    executed.dry_run = false;
    executed.readonly = false;
    executed.execution = Some(yugfs_core::dedup::DedupExecution {
        cloned_bytes: 8192,
        newly_shared_bytes: 8192,
        verified_files: 1,
        verification_read_bytes: 32768,
        ranges: vec![yugfs_core::dedup::ExecutedRange {
            target: "sample.bin".into(),
            offset: 0,
            length: 8192,
            verified: true,
            extents_before: 1,
            extents_after: Some(1),
        }],
        ..Default::default()
    });
    assert_matches_schema(&envelope_ok("dedup", json!(executed)), "dedup execution");
    #[cfg(feature = "experimental-hybrid")]
    {
        executed.mode = "hybrid-64k".into();
        executed.strategy.mode = executed.mode.clone();
        executed.strategy.whole_file_only = false;
        executed.strategy.block_size = 65536;
        executed.hybrid = Some(Default::default());
        assert_matches_schema(&envelope_ok("dedup", json!(executed)), "hybrid execution");
    }
    let dedup_failure = DedupFailureData {
        operation_id: "op-dedup-cancel-1".into(),
        dry_run: true,
        partial: true,
        warnings: vec!["扫描期间部分文件发生变化".into()],
        error: Error::new("CANCELLED", "scan", "操作已取消"),
    };
    let dedup_cancel = envelope_err("dedup", &cancel_err, json!(dedup_failure));
    assert_eq!(dedup_cancel["status"], "cancelled");
    assert_matches_schema(&dedup_cancel, "cancelled dedup");
    let mut partial = json!(dedup_failure);
    partial["execution"] = json!(executed.execution);
    partial["dryRun"] = json!(false);
    assert_matches_schema(
        &envelope_err("dedup", &cancel_err, partial),
        "partial dedup",
    );
}

fn sample_dedup_plan() -> DedupPlan {
    let caps = sample_caps();
    let root = DedupRootInfo {
        workspace_id: "ws-1".into(),
        name: "feat-demo".into(),
        path: PathBuf::from(r"R:\.yug\workspaces\demo\feat-demo"),
        project: Some("demo-1234".into()),
        volume: Some(caps.volume.clone()),
        cluster_bytes: Some(caps.cluster_bytes),
        active: false,
        eligible: true,
        excluded_files_due_to_skip: 1,
        scan_ok: true,
        skip_reason: None,
        warnings: vec![],
    };
    let left = PathBuf::from(r"R:\.yug\workspaces\demo\feat-demo\a.bin");
    let right = PathBuf::from(r"R:\.yug\workspaces\demo\feat-demo\b.bin");
    let extent = DedupExtent {
        vcn_start: 0,
        lcn: 1024,
        clusters: 2,
    };
    let coverage = MappingCoverage {
        mapped_bytes: 8192,
        sparse_hole_bytes: 0,
        delayed_bytes: 0,
        unknown_bytes: 0,
        tail_bytes: 0,
    };
    let file_info = |path: &PathBuf, lcn: i64| DedupFileInfo {
        workspace_id: "ws-1".into(),
        path: path.clone(),
        relative_path: path.file_name().unwrap().to_string_lossy().into_owned(),
        volume: caps.volume.clone(),
        file_id: "00000001:0123456789abcdef".into(),
        logical_bytes: 8192,
        allocated_bytes: 8192,
        cluster_bytes: caps.cluster_bytes,
        nlinks: 1,
        attrs: 0x20,
        last_write_time: 1_700_000_000_000_000_000,
        change_time: 1_700_000_000_000_000_000,
        copy_eligible: true,
        skip_reason: None,
        fully_shared: false,
        partial_shared: false,
        mapping_complete: true,
        coverage: coverage.clone(),
        mappings: vec![DedupExtent { lcn, ..extent }],
        unknown_bytes: 0,
        tail_bytes: 0,
    };
    let clone = PlannedClone {
        source: left.clone(),
        target: right.clone(),
        source_offset: 0,
        target_offset: 0,
        length: 8192,
        source_volume: caps.volume.clone(),
        target_volume: caps.volume.clone(),
        source_file_id: "00000001:0123456789abcdef".into(),
        target_file_id: "00000002:0123456789abcdef".into(),
        clusters: 2,
        source_lcn: 1024,
        target_lcn: 2048,
        already_shared_clusters: 0,
    };
    DedupPlan {
        #[cfg(feature = "experimental-hybrid")]
        hybrid: None,
        execution: None,
        operation_id: "op-dedup-1".into(),
        mode: "whole-file".into(),
        dry_run: true,
        execute: false,
        readonly: true,
        scope: DedupScopeReport {
            kind: "project".into(),
            project: Some("demo-1234".into()),
            management_root: Some(PathBuf::from(r"R:\.yug")),
            volumes: vec![DedupVolumeInfo {
                volume: caps.volume.clone(),
                file_system: caps.file_system.clone(),
                cluster_bytes: caps.cluster_bytes,
                block_refcounting: caps.block_refcounting,
                free_bytes: caps.free_bytes,
                cluster_state: caps.clone(),
            }],
            roots: vec![root],
            warnings: vec![],
        },
        strategy: DedupStrategyInfo {
            mode: "whole-file".into(),
            whole_file_only: true,
            block_size: 4096,
            keep_tail: true,
            hash_algorithm: "sha256".into(),
            quick_fingerprint: "head-tail-4k".into(),
        },
        timings: DedupTimings {
            total_ms: 12,
            resolve_ms: 1,
            scan_ms: 4,
            fingerprint_ms: 2,
            hash_ms: 3,
            plan_ms: 1,
            stats_ms: 1,
            stage_timings: StageTimings {
                total_ms: 12,
                scan_ms: 4,
                ..Default::default()
            },
        },
        summary: DedupSummary {
            logical_duplicate_bytes: 8192,
            already_shared_bytes: 0,
            planned_clone_bytes: 8192,
            estimated_reclaimable_bytes: 8192,
            mapped_physical_union_bytes: 16384,
            simulated_mapped_physical_union_bytes: 8192,
            unallocated_or_delayed_bytes: 0,
            unknown_mapping_bytes: 0,
            tail_bytes: 0,
            scanned_files: 3,
            considered_files: 2,
            skipped_files: 1,
            hardlink_alias_groups: 0,
            file_system_groups: 1,
            content_groups: 1,
            hash_read_bytes: 24576,
            fingerprint_hits: 0,
            full_hash_hits: 1,
            quick_fingerprint_read_bytes: 16384,
            full_hash_read_bytes: 8192,
            fingerprint_bytes: 8192,
            full_hash_bytes: 8192,
            quick_fingerprint_files: 2,
            full_hash_files: 2,
            changed_during_scan_files: 0,
            reuse_capabilities_queries: 2,
            complete: true,
        },
        volume_estimates: vec![VolumePhysicalEstimate {
            volume: caps.volume.clone(),
            cluster_bytes: caps.cluster_bytes,
            mapped_union_bytes: 16384,
            simulated_mapped_union_bytes: 8192,
            estimated_reclaimable_bytes: 8192,
            unallocated_or_delayed_bytes: 0,
            unknown_mapping_bytes: 0,
            tail_bytes: 0,
            complete: true,
        }],
        files: vec![file_info(&left, 1024), file_info(&right, 2048)],
        hardlinks: vec![HardlinkAlias {
            file_id: "00000003:0123456789abcdef".into(),
            canonical_path: r"R:\.yug\workspaces\demo\feat-demo\c.bin".into(),
            aliases: vec![r"R:\.yug\workspaces\demo\feat-demo\c-alias.bin".into()],
            nlinks: 2,
            excluded_reason: "hardlink-multiple-links".into(),
        }],
        content_groups: vec![ContentGroupReport {
            volume: caps.volume.clone(),
            length: 8192,
            master: left.clone(),
            members: vec![left.clone(), right.clone()],
            logical_duplicate_bytes: 8192,
            already_shared_bytes: 0,
            planned_clone_bytes: 8192,
            estimated_reclaimable_bytes: 8192,
            planned_clones: vec![clone.clone()],
            skip_reasons: vec![DedupSkip {
                path: Some(right.clone()),
                reason: "planned-clone".into(),
                detail: Some("主本 0".into()),
            }],
        }],
        planned_clones: vec![clone],
        skipped: vec![DedupSkip {
            path: Some(r"R:\.yug\workspaces\demo\feat-demo\tiny.bin".into()),
            reason: "below-one-cluster".into(),
            detail: Some("文件长度小于一个簇".into()),
        }],
        warnings: vec![],
        notes: vec!["仅提供只读整文件规划，不修改候选文件".into()],
        unmanaged_writes: vec![],
        operation_stats: OperationStats {
            requested_strategy: "whole-file".into(),
            actual_strategy: "whole-file".into(),
            scanned_files: 3,
            counts: sample_counts(),
            timings: StageTimings::default(),
            skip_reasons: vec![ReasonCount::new("below-one-cluster", 1)],
            ..Default::default()
        },
        persistence_status: PersistenceStatus::Disabled.as_str().into(),
        persisted: false,
    }
}

fn sample_counts() -> Counts {
    Counts {
        skipped: 1,
        logical_bytes: 16384,
        ..Default::default()
    }
}

#[test]
fn schema_validator_rejects_contract_violations() {
    let schema = cli_schema();
    let assert_invalid = |doc: Value, label: &str| {
        let errs = validate_against(schema, schema, &doc, "$");
        assert!(
            !errs.is_empty(),
            "反例 [{label}] 本应被 Schema 拒绝，但却通过了校验：{doc}"
        );
    };

    // 1. schemaVersion 错误
    assert_invalid(
        json!({
            "schemaVersion": 2,
            "operationId": "op-1",
            "command": "init",
            "success": true,
            "status": "completed",
            "data": sample_init(),
            "error": Value::Null,
            "warnings": []
        }),
        "wrong schemaVersion",
    );

    // 2. 顶层额外未声明字段
    assert_invalid(
        json!({
            "schemaVersion": 1,
            "operationId": "op-1",
            "command": "init",
            "success": true,
            "status": "completed",
            "data": sample_init(),
            "error": Value::Null,
            "warnings": [],
            "extraField": true
        }),
        "extra top-level field",
    );

    // 3. success=true 但 error 非空
    assert_invalid(
        json!({
            "schemaVersion": 1,
            "operationId": "op-1",
            "command": "init",
            "success": true,
            "status": "completed",
            "data": sample_init(),
            "error": Error::new("IO_ERROR", "probe", "bad"),
            "warnings": []
        }),
        "success with non-null error",
    );

    // 4. status=cancelled 但 error.code 不是 CANCELLED
    assert_invalid(
        json!({
            "schemaVersion": 1,
            "operationId": "op-1",
            "command": "clone",
            "success": false,
            "status": "cancelled",
            "data": Value::Null,
            "error": Error::new("IO_ERROR", "transfer", "not cancelled"),
            "warnings": []
        }),
        "cancelled with wrong error code",
    );

    // 5. success=true 但 command 不在 23 个合法命令枚举中
    assert_invalid(
        json!({
            "schemaVersion": 1,
            "operationId": "op-1",
            "command": "unknown cmd",
            "success": true,
            "status": "completed",
            "data": {},
            "error": Value::Null,
            "warnings": []
        }),
        "unknown command on success",
    );

    // 6. clone 载荷的 requestedMode 枚举非法
    let mut bad_plan = json!(sample_plan());
    bad_plan["requestedMode"] = json!("turbo-invalid");
    assert_invalid(envelope_ok("clone", bad_plan), "invalid requestedMode enum");
}

fn run_cli_in(home: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_yugfs"));
    cmd.env("YUGFS_HOME", home)
        .env_remove("YUGFS_STATS")
        .env_remove("YUGFS_STATS_HIDE_PROJECT_NAME")
        .args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn cli_stats_observability_end_to_end_and_fault_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let src = tmp.path().join("src.bin");
    fs::write(&src, vec![0x42u8; 4096]).unwrap();

    // 1. --version --json 符合契约且不建统计目录
    let (code, stdout, _) = run_cli_in(&home, &["--version", "--json"], &[]);
    assert_eq!(code, 0);
    let ver: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&ver, "version");
    assert_eq!(ver["command"], "version");
    assert_eq!(ver["data"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(!home.join("stats").exists());

    // 2. --dry-run 不创建统计库
    let dst_dry = tmp.path().join("dst-dry.bin");
    let (code, stdout, _) = run_cli_in(
        &home,
        &[
            "clone",
            src.to_str().unwrap(),
            dst_dry.to_str().unwrap(),
            "--mode",
            "copy",
            "--dry-run",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    let dry_v: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&dry_v, "clone dry-run");
    assert!(!home.join("stats").exists());

    // 3. YUGFS_STATS=off 不创建统计库
    let dst_off = tmp.path().join("dst-off.bin");
    let (code, _, _) = run_cli_in(
        &home,
        &[
            "clone",
            src.to_str().unwrap(),
            dst_off.to_str().unwrap(),
            "--mode",
            "copy",
            "--json",
        ],
        &[("YUGFS_STATS", "off")],
    );
    assert_eq!(code, 0);
    assert!(dst_off.exists());
    assert!(!home.join("stats").exists());

    // 4. 正常执行 clone 并验证 operationId 与 stats history 一致
    let dst_real = tmp.path().join("dst-real.bin");
    let (code, stdout, _) = run_cli_in(
        &home,
        &[
            "clone",
            src.to_str().unwrap(),
            dst_real.to_str().unwrap(),
            "--mode",
            "copy",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    let clone_v: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&clone_v, "clone copy");
    let op_id = clone_v["operationId"].as_str().unwrap().to_owned();

    // 5. stats status / summary / history / versions / compare / sample / capacity
    for (label, args) in [
        ("stats status", vec!["stats", "status", "--json"]),
        (
            "stats summary",
            vec![
                "stats",
                "summary",
                "--days",
                "7",
                "--group-by",
                "version",
                "--json",
            ],
        ),
        (
            "stats history",
            vec!["stats", "history", "--limit", "10", "--json"],
        ),
        ("stats dedup", vec!["stats", "dedup", "--json"]),
        ("stats versions", vec!["stats", "versions", "--json"]),
        (
            "stats compare",
            vec![
                "stats",
                "compare",
                env!("CARGO_PKG_VERSION"),
                env!("CARGO_PKG_VERSION"),
                "--operation",
                "clone",
                "--json",
            ],
        ),
        (
            "stats sample",
            vec![
                "stats",
                "sample",
                "--repo",
                tmp.path().to_str().unwrap(),
                "--json",
            ],
        ),
        (
            "stats capacity",
            vec!["stats", "capacity", "--days", "7", "--json"],
        ),
    ] {
        let (code, stdout, stderr) = run_cli_in(&home, &args, &[]);
        assert_eq!(code, 0, "{label} 失败: stderr={stderr} stdout={stdout}");
        let v: Value = serde_json::from_str(&stdout).unwrap();
        assert_matches_schema(&v, label);
        if label == "stats history" {
            assert_eq!(v["data"]["totalCount"], 1);
            assert_eq!(v["data"]["items"][0]["operationId"], op_id);
        }
        if label == "stats summary" {
            assert_eq!(v["data"]["operationsTotal"], 1);
            assert_eq!(v["data"]["operationsSucceeded"], 1);
            assert_eq!(v["data"]["historicalWrittenBytes"], 4096);
        }
    }

    // 6. stats export 流式 JSONL，且与 --json 互斥
    let (code, stdout, _) = run_cli_in(&home, &["stats", "export", "--format", "jsonl"], &[]);
    assert_eq!(code, 0);
    assert_eq!(stdout.lines().count(), 1);

    let (code, stdout, _) = run_cli_in(
        &home,
        &["stats", "export", "--format", "jsonl", "--json"],
        &[],
    );
    assert_eq!(code, 2);
    let err_v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(err_v["error"]["code"], "INVALID_ARGUMENT");

    // 7. stats prune --dry-run 与 --yes
    let (code, stdout, _) = run_cli_in(
        &home,
        &[
            "stats",
            "prune",
            "--before",
            "2099-01-01",
            "--dry-run",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    let preview: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&preview, "stats prune dry-run");
    assert_eq!(preview["data"]["operationEventsAffected"], 1);

    let (code, stdout, _) = run_cli_in(
        &home,
        &[
            "stats",
            "prune",
            "--before",
            "2099-01-01",
            "--yes",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    let pruned: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&pruned, "stats prune yes");
    assert_eq!(pruned["data"]["operationEventsAffected"], 1);

    // 8. 统计库损坏时，核心 clone 业务退出码与结果完全不受影响，且写入失败诊断持久化不随 CLI 退出丢失
    let corrupt_home = tmp.path().join("corrupt-home");
    fs::create_dir_all(corrupt_home.join("stats")).unwrap();
    fs::write(
        corrupt_home.join("stats").join("observability.sqlite3"),
        b"corrupt sqlite bytes",
    )
    .unwrap();
    let dst_corrupt = tmp.path().join("dst-corrupt.bin");
    let (code, stdout, _) = run_cli_in(
        &corrupt_home,
        &[
            "clone",
            src.to_str().unwrap(),
            dst_corrupt.to_str().unwrap(),
            "--mode",
            "copy",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    assert!(dst_corrupt.exists());
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&v, "clone with corrupt stats db");
    let corrupt_op_id = v["operationId"].as_str().unwrap().to_owned();

    // 独立新进程执行 stats status 仍能读出上一个退出的 CLI 进程记录的持久化写入失败诊断
    let (code, stdout, _) = run_cli_in(&corrupt_home, &["stats", "status", "--json"], &[]);
    assert_eq!(code, 0);
    let corrupt_st: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&corrupt_st, "stats status after corrupt write failure");
    assert!(
        corrupt_st["data"]["persistedWriteFailures"]
            .as_u64()
            .unwrap()
            >= 1,
        "expected persistedWriteFailures >= 1: {corrupt_st}"
    );
    assert_eq!(
        corrupt_st["data"]["recentDiagnostics"][0]["operationId"].as_str(),
        Some(corrupt_op_id.as_str())
    );
    assert_eq!(
        corrupt_st["data"]["recentDiagnostics"][0]["operationKind"].as_str(),
        Some("clone")
    );

    // 8b. 数据库文件只读/权限不足时，核心业务不受影响且持久化诊断可追踪
    let ro_home = tmp.path().join("readonly-home");
    fs::create_dir_all(ro_home.join("stats")).unwrap();
    let ro_db = ro_home.join("stats").join("observability.sqlite3");
    // 先通过一次正常 clone 初始化数据库，再将 SQLite 文件设为只读
    let dst_ro_init = tmp.path().join("dst-ro-init.bin");
    let (code, _, _) = run_cli_in(
        &ro_home,
        &[
            "clone",
            src.to_str().unwrap(),
            dst_ro_init.to_str().unwrap(),
            "--mode",
            "copy",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    let mut perms = fs::metadata(&ro_db).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&ro_db, perms).unwrap();
    let dst_ro = tmp.path().join("dst-ro.bin");
    let (code, stdout, _) = run_cli_in(
        &ro_home,
        &[
            "clone",
            src.to_str().unwrap(),
            dst_ro.to_str().unwrap(),
            "--mode",
            "copy",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    assert!(dst_ro.exists());
    let ro_clone: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&ro_clone, "clone with readonly stats db");
    let (code, stdout, _) = run_cli_in(&ro_home, &["stats", "status", "--json"], &[]);
    assert_eq!(code, 0);
    let ro_st: Value = serde_json::from_str(&stdout).unwrap();
    assert!(
        ro_st["data"]["persistedWriteFailures"].as_u64().unwrap() >= 1,
        "expected persisted diagnostic for readonly db: {ro_st}"
    );
    // 恢复可写属性以便 tempdir 清理
    let mut perms = fs::metadata(&ro_db).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    let _ = fs::set_permissions(&ro_db, perms);

    // 9. 1、3、5、10 并发 CLI 子进程冷启动同时执行 clone（重复验证），全部成功且事件零丢失
    for &(n_procs, rounds) in &[(1usize, 1usize), (3, 1), (5, 2), (10, 3)] {
        for round in 0..rounds {
            let conc_home = tmp.path().join(format!("conc-home-{n_procs}-r{round}"));
            fs::create_dir_all(&conc_home).unwrap();
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(n_procs));
            let mut handles = Vec::new();
            for i in 0..n_procs {
                let h = conc_home.clone();
                let s = src.clone();
                let d = tmp
                    .path()
                    .join(format!("conc-dst-{n_procs}-r{round}-{i}.bin"));
                let b = std::sync::Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    b.wait();
                    let (code, stdout, stderr) = run_cli_in(
                        &h,
                        &[
                            "clone",
                            s.to_str().unwrap(),
                            d.to_str().unwrap(),
                            "--mode",
                            "copy",
                            "--json",
                        ],
                        &[],
                    );
                    assert_eq!(
                        code, 0,
                        "并发子进程 n={n_procs} round={round} idx={i} 失败: stderr={stderr} stdout={stdout}"
                    );
                    assert!(d.exists());
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
            let (code, stdout, _) = run_cli_in(&conc_home, &["stats", "status", "--json"], &[]);
            assert_eq!(code, 0);
            let st: Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(
                st["data"]["operationEventCount"],
                json!(n_procs as u64),
                "并发 n={n_procs} round={round} 统计事件丢失: {st}"
            );
            assert_eq!(
                st["data"]["persistedWriteFailures"].as_u64().unwrap_or(0),
                0,
                "并发 n={n_procs} round={round} 不应产生写入失败诊断: {st}"
            );
        }
    }

    // 10. 外部目录 workspace stats --deep 与 workspace settle --deep 契约与自动容量采样验证
    let ext_dir = tmp.path().join("ext-worktree");
    fs::create_dir_all(&ext_dir).unwrap();
    fs::write(ext_dir.join("a.bin"), vec![0x7Au8; 16 * 1024]).unwrap();

    let (code, stdout, stderr) = run_cli_in(
        &home,
        &[
            "workspace",
            "stats",
            ext_dir.to_str().unwrap(),
            "--deep",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0, "external workspace stats 失败: {stderr} {stdout}");
    let ws_v: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&ws_v, "external workspace stats");
    assert!(ws_v["data"]["deep"]["exclusivePhysicalClusterBytes"].is_u64());
    assert_eq!(ws_v["data"]["deep"]["sharedWithPeersBytes"], 0);

    let (code, stdout, stderr) = run_cli_in(
        &home,
        &[
            "workspace",
            "settle",
            "--worktree",
            ext_dir.to_str().unwrap(),
            "--deep",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0, "workspace settle 失败: {stderr} {stdout}");
    let settle_v: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&settle_v, "workspace settle");
    assert_eq!(settle_v["data"]["persisted"], true);
    assert_eq!(settle_v["data"]["persistenceStatus"], "persisted");

    // 10b. workspace settle 在禁用与数据库损坏时绝不返回虚假 persisted=true
    let (code, stdout, _) = run_cli_in(
        &home,
        &[
            "workspace",
            "settle",
            "--worktree",
            ext_dir.to_str().unwrap(),
            "--json",
        ],
        &[("YUGFS_STATS", "off")],
    );
    assert_eq!(code, 0);
    let settle_off: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&settle_off, "workspace settle disabled");
    assert_eq!(settle_off["data"]["persisted"], false);
    assert_eq!(settle_off["data"]["persistenceStatus"], "disabled");

    let (code, stdout, _) = run_cli_in(
        &corrupt_home,
        &[
            "workspace",
            "settle",
            "--worktree",
            ext_dir.to_str().unwrap(),
            "--deep",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    let settle_fail: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&settle_fail, "workspace settle failed");
    assert_eq!(settle_fail["data"]["persisted"], false);
    assert_eq!(settle_fail["data"]["persistenceStatus"], "failed");
    assert!(
        !settle_fail["data"]["warnings"]
            .as_array()
            .unwrap()
            .is_empty(),
        "expected failure warning: {settle_fail}"
    );

    // 10c. stats sample 准确报告 disabled / failed / partial 状态
    let (code, stdout, _) = run_cli_in(
        &home,
        &[
            "stats",
            "sample",
            "--repo",
            tmp.path().to_str().unwrap(),
            "--json",
        ],
        &[("YUGFS_STATS", "off")],
    );
    assert_eq!(code, 0);
    let sample_off: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&sample_off, "stats sample disabled");
    assert_eq!(sample_off["data"]["persisted"], false);
    assert_eq!(sample_off["data"]["persistenceStatus"], "disabled");

    let (code, stdout, _) = run_cli_in(
        &corrupt_home,
        &[
            "stats",
            "sample",
            "--repo",
            tmp.path().to_str().unwrap(),
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    let sample_fail: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&sample_fail, "stats sample failed");
    assert_eq!(sample_fail["data"]["persisted"], false);
    assert_eq!(sample_fail["data"]["persistenceStatus"], "failed");

    let (code, stdout, _) = run_cli_in(
        &home,
        &[
            "stats",
            "sample",
            "--repo",
            ext_dir.to_str().unwrap(),
            "--deep",
            "--json",
        ],
        &[],
    );
    assert_eq!(code, 0);
    let sample_partial: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&sample_partial, "stats sample partial");
    assert_eq!(sample_partial["data"]["persisted"], false);
    assert_eq!(sample_partial["data"]["persistenceStatus"], "partial");

    // settle 之后自动记录了 volume_samples 和 deep_samples，summary 中能看到周期容量摘要
    let (code, stdout, _) = run_cli_in(&home, &["stats", "status", "--json"], &[]);
    assert_eq!(code, 0);
    let st2: Value = serde_json::from_str(&stdout).unwrap();
    assert!(st2["data"]["volumeSampleCount"].as_u64().unwrap() >= 1);
    assert!(st2["data"]["deepSampleCount"].as_u64().unwrap() >= 1);

    let (code, stdout, _) = run_cli_in(&home, &["stats", "summary", "--days", "1", "--json"], &[]);
    assert_eq!(code, 0);
    let sum2: Value = serde_json::from_str(&stdout).unwrap();
    assert_matches_schema(&sum2, "summary with volumeCapacityPeriod");
    assert!(sum2["data"]["volumeCapacityPeriod"].is_object());
}
