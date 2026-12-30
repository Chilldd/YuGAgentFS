//! Phase 1A 去重只读规划的真实隔离回归（显式 opt-in，默认 #[ignore]）。
//! 通过 `cargo test -p yugfs --test dedup_phase1a -- --ignored` 显式运行。
//! 运行环境变量：
//! - `YUGFS_PHASE1A_SANDBOX`：位于支持块克隆 ReFS 卷上的全新空目录（可写）。
//! - `YUGFS_PHASE1A_VOLUME_DESC`：与目标 ReFS 卷挂载匹配的真实卷描述文件路径（只读拷贝到隔离 NTFS HOME）。
//!
//! 测试不向真实卷登记目录写入，也不改动任何已有工作空间。
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use yugfs_core::Engine;
use yugfs_core::dedup::{DedupOptions, DedupScope};
use yugfs_core::storage::{CancelToken, CloneMode};
use yugfs_core::workspace::{self, Options};

fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn sandbox() -> tempfile::TempDir {
    let parent = std::env::var_os("YUGFS_PHASE1A_SANDBOX")
        .map(PathBuf::from)
        .expect("必须显式设置 YUGFS_PHASE1A_SANDBOX 到 ReFS 卷上的全新空目录；测试不会跳过");
    assert!(
        parent.is_dir(),
        "YUGFS_PHASE1A_SANDBOX 必须是已存在的目录: {}",
        parent.display()
    );
    assert!(
        fs::read_dir(&parent).unwrap().next().is_none(),
        "YUGFS_PHASE1A_SANDBOX 必须显式指向新建的空目录；测试不会创建或清理父目录"
    );
    tempfile::Builder::new()
        .prefix("phase1a-dedup-")
        .tempdir_in(&parent)
        .expect("无法在实验父目录创建唯一临时目录")
}

fn prepare_isolated_home() -> tempfile::TempDir {
    let desc = std::env::var_os("YUGFS_PHASE1A_VOLUME_DESC")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .expect("必须显式设置 YUGFS_PHASE1A_VOLUME_DESC 到匹配挂载卷的描述文件路径");
    assert!(desc.is_file(), "卷描述文件不存在: {}", desc.display());
    let file_name = desc
        .file_name()
        .ok_or_else(|| "卷描述文件名无效".to_string())
        .unwrap();
    let home_parent = std::env::var_os("YUGFS_PHASE1A_HOME_PARENT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("D:/YuG-Workspaces-Sparse"));
    assert!(
        home_parent.is_dir(),
        "隔离 HOME 父目录不存在: {}",
        home_parent.display()
    );
    let home = tempfile::Builder::new()
        .prefix("phase1a-home-")
        .tempdir_in(&home_parent)
        .expect("无法在独立 NTFS 临时目录创建隔离 HOME");
    let dest = home.path().join(&file_name);
    fs::copy(&desc, &dest).expect("只读复制卷描述文件失败");
    assert!(
        fs::read_dir(home.path())
            .unwrap()
            .all(|e| e.unwrap().file_name() == file_name),
        "隔离 HOME 只能包含卷描述文件，不得复制 roots 等其他登记"
    );
    // 所有核心与 CLI 调用共享同一隔离 HOME；drop 时清理隔离描述副本。
    unsafe {
        std::env::set_var("YUGFS_HOME", home.path());
        std::env::set_var("YUGFS_STATS", "off");
    }
    home
}

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(repo)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@localhost",
            "-c",
            "core.hooksPath=NUL",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn init_repo(base: &Path, name: &str) -> PathBuf {
    let repo = base.join(name);
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    fs::write(repo.join("README.md"), "phase1a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    repo
}

fn write_pattern(path: &Path, len: usize, seed: u8) {
    let mut f = File::create(path).unwrap();
    let mut left = len;
    let mut x = seed as u64;
    let mut b = vec![0u8; 64 * 1024];
    while left > 0 {
        let n = left.min(b.len());
        for v in &mut b[..n] {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            *v = (x >> 33) as u8;
        }
        f.write_all(&b[..n]).unwrap();
        left -= n;
    }
    f.sync_all().unwrap();
}

fn hash(path: &Path) -> String {
    let mut f = File::open(path).unwrap();
    let mut h = Sha256::new();
    let mut b = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut b).unwrap();
        if n == 0 {
            break;
        }
        h.update(&b[..n]);
    }
    format!("{:x}", h.finalize())
}

fn ws_project(ws_path: &Path) -> String {
    ws_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .expect("工作空间路径缺少项目目录")
        .to_owned()
}

fn create_ws(engine: &Engine, repo: &Path, name: &str) -> PathBuf {
    let opts = Options {
        repo: repo.to_path_buf(),
        name: Some(name.into()),
        branch: None,
        new_branch: None,
        mode: yugfs_core::workspace::Mode::Standard,
        ..Default::default()
    };
    let ws = engine.create_workspace(&opts).expect("创建工作空间失败");
    ws.path
}

fn run_cli(cwd: &Path, home: &Path, args: &[&str]) -> (i32, Option<Value>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_yugfs"))
        .current_dir(cwd)
        .env("YUGFS_HOME", home)
        .env("YUGFS_STATS", "off")
        .args(args)
        .output()
        .unwrap();
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let v: Option<Value> = if args.contains(&"--json") {
        assert!(
            !stdout.trim().is_empty(),
            "--json 命令必须输出 JSON args={args:?} code={code}\nstderr={stderr}"
        );
        Some(serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!("CLI 未输出合法 JSON args={args:?} code={code}: {e}\nstdout={stdout}\nstderr={stderr}")
        }))
    } else {
        None
    };
    (code, v, stdout, stderr)
}

#[test]
#[ignore = "需要显式 YUGFS_PHASE1A_SANDBOX 与 YUGFS_PHASE1A_VOLUME_DESC；通过 --ignored 运行"]
fn phase1a_isolated_dedup_plan_readonly_and_consistency() {
    let _guard = env_lock();
    let home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    let repo = init_repo(base, "repo");
    let mgmt = base.join("mgmt");
    let info =
        workspace::init(&repo, Some(&mgmt), false).expect("Phase 1A 隔离环境初始化管理根失败");
    assert!(info.initialized);
    let a = create_ws(&engine, &repo, "a");
    let b = create_ws(&engine, &repo, "b");
    assert!(a.is_dir() && b.is_dir());

    // 独立重复文件组：相同内容位于不同物理簇。
    let dup_a = a.join("dup-a.bin");
    let dup_b = b.join("dup-b.bin");
    write_pattern(&dup_a, 16384, 7);
    write_pattern(&dup_b, 16384, 7);
    // 相同前缀不同尾部：不应归入同一内容组。
    let pre_a = a.join("pre-a.bin");
    let pre_b = b.join("pre-b.bin");
    {
        let mut f = File::create(&pre_a).unwrap();
        f.write_all(&[1u8; 8192]).unwrap();
        f.write_all(&[2u8; 4096]).unwrap();
        f.sync_all().unwrap();
    }
    {
        let mut f = File::create(&pre_b).unwrap();
        f.write_all(&[1u8; 8192]).unwrap();
        f.write_all(&[3u8; 4096]).unwrap();
        f.sync_all().unwrap();
    }
    // 非对齐尾部：只计划完整簇区间，尾部保持原样。
    let tail_a = a.join("tail-a.bin");
    let tail_b = b.join("tail-b.bin");
    write_pattern(&tail_a, 4096 * 2 + 123, 9);
    write_pattern(&tail_b, 4096 * 2 + 123, 9);
    // 小文件低于一个簇：跳过。
    fs::write(a.join("small.bin"), b"tiny").unwrap();
    fs::write(b.join("small.bin"), b"tiny").unwrap();
    // 硬链接：同一受管目录下两个目录项指向同一文件身份，首版排除。
    let h1 = a.join("hard-1.bin");
    let h2 = a.join("hard-2.bin");
    write_pattern(&h1, 8192, 11);
    fs::hard_link(&h1, &h2).unwrap();
    // 重解析点（Junction）：不得跟随目标目录。
    let outside = base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    write_pattern(&outside.join("secret-dup.bin"), 8192, 13);
    let junction = b.join("junction");
    let out = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(junction.to_string_lossy().replace('/', "\\"))
        .arg(outside.to_string_lossy().replace('/', "\\"))
        .output()
        .unwrap();
    assert!(out.status.success(), "创建 Junction 失败: {out:?}");

    // 记录分析前的候选文件内容与时间，验证只读不改候选。
    let before: Vec<(PathBuf, String, u64)> = [&dup_a, &dup_b, &tail_a, &tail_b, &h1]
        .into_iter()
        .map(|p| (p.clone(), hash(p), fs::metadata(p).unwrap().len()))
        .collect();
    let pre_secs: Vec<(PathBuf, u64)> = [&dup_a, &dup_b]
        .into_iter()
        .map(|p| {
            let md = fs::metadata(p).unwrap();
            let t = md
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            (p.clone(), t)
        })
        .collect();

    let plan = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo.clone(),
            project: Some(ws_project(&a)),
        }))
        .expect("只读去重规划失败");

    assert!(plan.dry_run && plan.readonly && !plan.execute);
    assert_eq!(plan.mode, "whole-file");
    assert!(plan.strategy.whole_file_only && plan.strategy.keep_tail);
    assert_eq!(plan.strategy.block_size, 4096);
    assert_eq!(
        plan.summary.content_groups, 2,
        "应为 dup 与 tail 两个内容组"
    );
    // 逻辑重复按完整文件长度：16384 + (8192 + 123)，已共享/拟克隆仅完整簇。
    assert_eq!(plan.summary.logical_duplicate_bytes, 16384 + 8192 + 123);
    assert_eq!(plan.summary.already_shared_bytes, 0);
    assert_eq!(plan.summary.planned_clone_bytes, 16384 + 8192);
    assert_eq!(plan.summary.estimated_reclaimable_bytes, 24576);
    assert_eq!(plan.summary.tail_bytes, 123);
    assert!(plan.summary.scanned_files >= 8);
    assert_eq!(plan.summary.hardlink_alias_groups, 1);
    assert!(plan.summary.complete);
    assert!(plan.hardlinks.len() == 1 && plan.hardlinks[0].nlinks >= 2);
    assert!(
        plan.files
            .iter()
            .all(|f| f.nlinks == 1 || f.skip_reason.is_some())
    );
    // 硬链接文件与 Junction 指向的目录外文件均不进入配对。
    assert!(
        !plan
            .content_groups
            .iter()
            .any(|g| g.members.iter().any(|m| m.ends_with("secret-dup.bin")))
    );
    assert!(plan.skipped.iter().any(|s| s.reason == "below-one-cluster"));
    assert!(
        plan.skipped
            .iter()
            .any(|s| s.reason == "hardlink-multiple-links")
    );
    assert!(
        plan.skipped.iter().any(|s| s.reason == "reparse-point"
            || s.path.as_ref().is_some_and(|p| p.ends_with("junction")))
    );
    // 每卷的物理并集估算：前后差与汇总一致且不重复估算。
    assert_eq!(plan.volume_estimates.len(), 1);
    let est = &plan.volume_estimates[0];
    assert_eq!(
        est.estimated_reclaimable_bytes,
        plan.summary.estimated_reclaimable_bytes
    );
    assert_eq!(
        est.mapped_union_bytes - est.simulated_mapped_union_bytes,
        est.estimated_reclaimable_bytes
    );
    assert_eq!(est.tail_bytes, 123);
    // 计划中只出现完整簇区间，不包含尾部 123 字节。
    for clone in &plan.planned_clones {
        assert_eq!(clone.length % 4096, 0, "{clone:?}");
        assert_eq!(clone.source_offset, clone.target_offset);
    }
    // 候选文件内容与长度未被修改，且没有执行克隆。
    for (p, h, len) in &before {
        assert_eq!(hash(p), *h, "{} 内容被修改", p.display());
        assert_eq!(fs::metadata(p).unwrap().len(), *len);
    }
    for (p, t) in &pre_secs {
        let t2 = fs::metadata(p)
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert_eq!(t2, *t, "{} 修改时间被改写", p.display());
    }
    // 能力查询去重：按卷 GUID 缓存，重复查询次数大于 0。
    assert!(
        plan.summary.reuse_capabilities_queries > 0,
        "应复用已查询能力"
    );
    // JSON 序列化成功且关键字段与结构一致。
    let v = serde_json::to_value(&plan).unwrap();
    assert_eq!(v["summary"]["contentGroups"], 2);
    assert_eq!(
        v["summary"]["estimatedReclaimableBytes"],
        plan.summary.estimated_reclaimable_bytes
    );

    // CLI 只读 JSON 与人读摘要一致（隔离 HOME）。
    let repo_s = repo.to_string_lossy().into_owned();
    let project = ws_project(&a);
    let (code, json_out, json_stdout, err) = run_cli(
        base,
        home.path(),
        &[
            "--json",
            "dedup",
            "--repo",
            &repo_s,
            "--project",
            &project,
            "--dry-run",
        ],
    );
    assert_eq!(code, 0, "{json_stdout} {err}");
    let json_out = json_out.expect("--json 应输出 JSON");
    let data = &json_out["data"];
    assert_eq!(data["dryRun"], true);
    assert_eq!(data["readonly"], true);
    assert_eq!(data["execute"], false);
    assert_eq!(data["summary"]["logicalDuplicateBytes"], 16384 + 8192 + 123);
    assert_eq!(data["summary"]["plannedCloneBytes"], 16384 + 8192);
    let (hcode, _, human, herr) = run_cli(
        base,
        home.path(),
        &[
            "dedup",
            "--repo",
            &repo_s,
            "--project",
            &project,
            "--dry-run",
        ],
    );
    assert_eq!(hcode, 0, "{human} {herr}");
    assert!(human.contains("逻辑重复 24699 B"), "{human}");
    assert!(human.contains("拟克隆 24576 B"), "{human}");
    assert!(human.contains("内容组 2"), "{human}");
    assert!(human.contains("扫描文件 13"), "{human}");

    // 未声明停写的执行及混合模式必须拒绝。
    let (ec, ev, _, _) = run_cli(
        base,
        home.path(),
        &[
            "--json",
            "dedup",
            "--repo",
            &repo_s,
            "--project",
            &project,
            "--execute",
        ],
    );
    assert_eq!(ec, 2);
    assert_eq!(ev.unwrap()["error"]["code"], "INVALID_ARGUMENT");
    let (hc, hv, _, _) = run_cli(
        base,
        home.path(),
        &[
            "--json",
            "dedup",
            "--repo",
            &repo_s,
            "--project",
            &project,
            "--dry-run",
            "--mode",
            "hybrid",
        ],
    );
    assert_eq!(hc, 2);
    assert_eq!(hv.unwrap()["error"]["code"], "INVALID_ARGUMENT");

    // 取消：已取消的令牌立即返回 CANCELLED（退出码 130）。
    let token = CancelToken::default();
    token.cancel();
    let cancelled = engine
        .plan_dedup(
            &DedupOptions::new(DedupScope::Project {
                repo: repo.clone(),
                project: Some(ws_project(&a)),
            })
            .cancel(token),
        )
        .expect_err("取消后应返回错误");
    assert_eq!(cancelled.code, "CANCELLED");
    assert_eq!(cancelled.exit_code(), 130);
    let failure = cancelled.data.as_ref().expect("取消错误应带诊断数据");
    assert_eq!(failure["dryRun"], true);
    assert_eq!(failure["partial"], true);
    assert_eq!(failure["error"]["code"], "CANCELLED");

    // 部分共享语义：先让 A 组的一个独立副本与另一文件共享物理簇，再分析。
    // 现有工作空间已存在，通过 Clone 模式生成一个共享 A 的副本文件，观察内容组不会把已共享成员误判为独立。
    let shared_target = a.join("shared-from-dup.bin");
    let report = engine
        .clone_path(&dup_a, &shared_target)
        .mode(CloneMode::Clone)
        .run()
        .expect("克隆副本失败");
    let _ = report;
    let plan2 = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo.clone(),
            project: Some(ws_project(&a)),
        }))
        .expect("第二次规划失败");
    let g = plan2
        .content_groups
        .iter()
        .find(|g| g.length == 16384)
        .expect("应保留 16384 字节内容组");
    assert_eq!(g.members.len(), 3, "A/B/shared 三个目录项同内容");
    assert!(g.already_shared_bytes > 0, "应识别已有共享区间");
    assert!(
        g.planned_clone_bytes < 2 * 16384,
        "已共享或部分共享不应重复计划整份克隆"
    );
    assert!(plan2.summary.logical_duplicate_bytes >= 2 * 16384);
    // 已共享字节 + 拟克隆字节 不应简单超过逻辑重复上限（重复估算防护）。
    assert!(g.already_shared_bytes + g.planned_clone_bytes <= g.logical_duplicate_bytes);

    // 扫描期间文件变化：在分析前删除一个成员，结果中该路径不得出现在内容组中。
    fs::remove_file(&tail_b).unwrap();
    let plan3 = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo.clone(),
            project: Some(ws_project(&a)),
        }))
        .expect("第三次规划失败");
    assert!(
        !plan3
            .content_groups
            .iter()
            .any(|g| g.members.iter().any(|m| m.ends_with("tail-b.bin")))
    );

    // 非受管任意路径不由 dedup 接受为选择器。
    let (pc, pv, _, _) = run_cli(
        base,
        home.path(),
        &[
            "--json",
            "dedup",
            outside.to_string_lossy().as_ref(),
            "--dry-run",
        ],
    );
    assert_eq!(pc, 2);
    assert_eq!(pv.unwrap()["error"]["code"], "INVALID_ARGUMENT");
}

#[test]
#[ignore = "需要显式 YUGFS_PHASE1A_SANDBOX 与 YUGFS_PHASE1A_VOLUME_DESC；通过 --ignored 运行"]
fn phase1a_scope_isolation_and_unauthorized_rejection() {
    let _guard = env_lock();
    let _home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    let repo_a = init_repo(base, "project-a");
    let repo_b = init_repo(base, "project-b");
    let mgmt = base.join("mgmt");
    let info =
        workspace::init(&repo_a, Some(&mgmt), false).expect("Phase 1A 隔离环境初始化管理根失败");
    assert!(info.initialized);
    let ws_a1 = create_ws(&engine, &repo_a, "a1");
    let ws_a2 = create_ws(&engine, &repo_a, "a2");
    let ws_b = create_ws(&engine, &repo_b, "b1");
    let project_a = ws_project(&ws_a1);
    let project_b = ws_project(&ws_b);
    assert_ne!(project_a, project_b);
    // 两个项目各自放入重复内容，确保项目过滤不会跨项目扫描。
    write_pattern(&ws_a1.join("a-dup.bin"), 8192, 21);
    write_pattern(&ws_a2.join("a-dup.bin"), 8192, 21);
    write_pattern(&ws_b.join("b-dup.bin"), 8192, 22);
    write_pattern(&ws_b.join("b-dup-2.bin"), 8192, 22);
    let only_a = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo_a.clone(),
            project: Some(project_a.clone()),
        }))
        .expect("项目 A 去重规划失败");
    assert!(
        only_a
            .scope
            .roots
            .iter()
            .all(|r| r.project.as_deref() == Some(project_a.as_str()))
    );
    assert!(
        only_a
            .content_groups
            .iter()
            .all(|g| g.members.iter().all(|m| !ws_b.starts_with(m)))
    );
    let only_b = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo_b.clone(),
            project: Some(project_b.clone()),
        }))
        .expect("项目 B 去重规划失败");
    assert!(
        only_b
            .scope
            .roots
            .iter()
            .all(|r| r.project.as_deref() == Some(project_b.as_str()))
    );
    assert!(only_b.content_groups.iter().all(|g| {
        g.members
            .iter()
            .all(|m| !ws_a1.starts_with(m) && !ws_a2.starts_with(m))
    }));
    // 显式项目键只匹配该项目；伪造/越权项目必须拒绝。
    let cross = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo_a.clone(),
            project: Some("not-registered".into()),
        }))
        .expect_err("未登记项目键必须拒绝");
    assert_eq!(cross.code, "INVALID_ARGUMENT");
    // 用项目 A 键从项目 B 路径选择：按显式键只返回项目 A，不混入项目 B 工作空间。
    let cross_b = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo_b.clone(),
            project: Some(project_a.clone()),
        }))
        .expect("显式项目键按项目过滤");
    assert_eq!(cross_b.scope.project.as_deref(), Some(project_a.as_str()));
    assert!(
        cross_b
            .scope
            .roots
            .iter()
            .all(|r| r.project.as_deref() == Some(project_a.as_str()))
    );
    // 裸命令：项目根目录不是当前受管工作空间，必须明确拒绝；工作空间目录才唯一确定。
    let bare_repo = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo_a.clone(),
            project: None,
        }))
        .expect_err("项目根目录不能隐式选中整个项目工作空间");
    assert_eq!(bare_repo.code, "INVALID_ARGUMENT");
    let current_a = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: ws_a1.clone(),
            project: None,
        }))
        .expect("唯一当前受管工作空间应可分析");
    assert_eq!(current_a.scope.kind, "current");
    assert_eq!(current_a.scope.project, None);
    assert_eq!(current_a.scope.roots.len(), 1);
    assert_eq!(current_a.scope.roots[0].path, ws_a1);
    assert!(
        current_a.content_groups.is_empty(),
        "单工作空间内只有一份 a-dup，不应与同项目另一空间配对"
    );
    // 多工作空间裸命令拒绝；显式两个 workspace 才允许。
    let bare_multi = engine.plan_dedup(&DedupOptions::new(DedupScope::Project {
        repo: repo_a.clone(),
        project: None,
    }));
    assert!(bare_multi.is_err());
    let multi = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Workspaces {
            repo: repo_a.clone(),
            project: None,
            targets: vec!["a1".into(), "a2".into()],
        }))
        .expect("显式双工作空间规划失败");
    assert_eq!(multi.scope.kind, "workspaces");
    assert_eq!(multi.scope.roots.len(), 2);
    assert_eq!(multi.summary.content_groups, 1);
    // 未授权目录：普通 Git 仓库不属于受管根，--workspace 不能选任意路径。
    let outside = base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let outside_err = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Workspaces {
            repo: repo_a.clone(),
            project: None,
            targets: vec![outside.to_string_lossy().into_owned()],
        }))
        .expect_err("未授权路径必须拒绝");
    assert_eq!(outside_err.code, "WORKSPACE_NOT_FOUND");
    // 失效/被替换记录：删除工作空间目录后记录身份不匹配，不得被当成有效扫描根。
    fs::rename(&ws_a1, base.join("replaced-a1")).unwrap();
    let stale = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Workspaces {
            repo: repo_a.clone(),
            project: None,
            targets: vec!["a1".into()],
        }))
        .expect("失效记录应结构化跳过而非扫描");
    assert!(stale.scope.roots.iter().any(|r| r.workspace_id
        == current_a.scope.roots[0].workspace_id
        && r.skip_reason.is_some()));
    assert!(
        stale
            .files
            .iter()
            .all(|f| !f.path.starts_with(base.join("replaced-a1")))
    );
}
// 隔离真实链路：已登记普通非 Git 目录工作空间、扫描前替换根目录、裸命令范围边界与组外引用/跨组部分共享。
fn derive_plain(engine: &Engine, src: &Path, name: &str) -> PathBuf {
    use yugfs_core::workspace::{DeriveOptions, DeriveSource, InheritIgnoredPolicy};
    let opts = DeriveOptions {
        repo: src.to_path_buf(),
        name: Some(name.into()),
        source: DeriveSource::Current {
            include_untracked: true,
            inherit_ignored: InheritIgnoredPolicy::None,
            allow_staged_flatten: false,
        },
        ..Default::default()
    };
    engine
        .derive_workspace(&opts)
        .expect("派生普通目录工作空间失败")
        .path
}

#[test]
#[ignore = "需要显式 YUGFS_PHASE1A_SANDBOX 与 YUGFS_PHASE1A_VOLUME_DESC；通过 --ignored 运行"]
fn phase1a_plain_directory_and_root_replacement_and_group_sharing() {
    let _guard = env_lock();
    let home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    // 普通非 Git 目录工作空间（现有目录派生规则）。
    let plain_src = base.join("plain-src");
    fs::create_dir_all(plain_src.join("nested")).unwrap();
    write_pattern(&plain_src.join("p-dup.bin"), 16384, 41);
    fs::write(plain_src.join("nested/readme.txt"), b"plain\n").unwrap();
    // 普通目录来源经可访问的同卷仓库确定管理根（layout 以主仓卷初始化）。
    let anchor = init_repo(base, "plain-anchor");
    let mgmt = base.join("mgmt");
    let info = workspace::init(&anchor, Some(&mgmt), false).expect("普通目录隔离初始化失败");
    assert!(info.initialized);
    let pw1 = derive_plain(&engine, &plain_src, "p1");
    let pw2 = derive_plain(&engine, &plain_src, "p2");
    assert!(pw1.is_dir() && pw2.is_dir());
    write_pattern(&pw1.join("p-dup.bin"), 16384, 41);
    write_pattern(&pw2.join("p-dup.bin"), 16384, 41);
    let project = ws_project(&pw1);
    let plan = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: plain_src.clone(),
            project: Some(project.clone()),
        }))
        .expect("普通目录工作空间应可分析");
    assert_eq!(
        plan.scope.roots.len(),
        2,
        "两个已登记普通工作空间都在范围内"
    );
    assert!(plan.scope.roots.iter().all(|r| r.eligible && r.scan_ok));
    assert_eq!(plan.summary.content_groups, 1);
    assert_eq!(plan.summary.logical_duplicate_bytes, 16384);
    for (dir, allowed) in [
        (plain_src.join("nested"), false),
        (pw1.join("nested"), true),
    ] {
        let result = engine.plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: dir,
            project: None,
        }));
        if allowed {
            assert_eq!(result.unwrap().scope.roots.len(), 1);
        } else {
            assert_eq!(result.unwrap_err().code, "INVALID_ARGUMENT");
        }
    }
    let outside = base.join("plain-outside");
    fs::create_dir_all(&outside).unwrap();
    let bare_err = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: outside.clone(),
            project: None,
        }))
        .expect_err("未受管目录不能因项目唯一被授权");
    assert_eq!(bare_err.code, "INVALID_ARGUMENT");
    // 未登记普通目录不得被 --workspace 选中，也不得被假装登记成普通记录绕过。
    let unreg = base.join("unregistered-plain");
    fs::create_dir_all(&unreg).unwrap();
    write_pattern(&unreg.join("p-dup.bin"), 16384, 41);
    let err = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Workspaces {
            repo: plain_src.clone(),
            project: None,
            targets: vec![unreg.to_string_lossy().into_owned()],
        }))
        .expect_err("未登记普通目录必须拒绝");
    assert_eq!(err.code, "WORKSPACE_NOT_FOUND");

    // 扫描前替换根目录：把普通工作空间改为 Junction 指向另一目录（或替换目录身份），不得枚举。
    let target = base.join("replacement-target");
    fs::create_dir_all(&target).unwrap();
    write_pattern(&target.join("p-dup.bin"), 16384, 41);
    let replaced = pw1.with_file_name(format!(
        "{}.orig",
        pw1.file_name().unwrap().to_string_lossy()
    ));
    fs::rename(&pw1, &replaced).unwrap();
    let out = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(pw1.to_string_lossy().replace('/', "\\"))
        .arg(target.to_string_lossy().replace('/', "\\"))
        .output()
        .unwrap();
    assert!(out.status.success(), "创建替换 Junction 失败: {out:?}");
    let stale = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: plain_src.clone(),
            project: Some(project.clone()),
        }))
        .expect("替换目录应结构化跳过");
    let root = stale
        .scope
        .roots
        .iter()
        .find(|r| r.path == pw1)
        .expect("应保留被替换根的报告");
    assert!(
        !root.eligible || !root.scan_ok,
        "被替换根不得视为有效扫描根"
    );
    assert!(root.skip_reason.is_some(), "{root:?}");
    assert!(
        stale
            .files
            .iter()
            .all(|f| f.path != target.join("p-dup.bin")),
        "被替换目录内的文件不得被枚举"
    );
    assert!(
        stale
            .content_groups
            .iter()
            .all(|g| g.members.iter().all(|m| !m.starts_with(&pw1))),
        "被替换根不得出现在内容组"
    );
    fs::remove_dir(&pw1).unwrap();
    fs::rename(&replaced, &pw1).unwrap();

    // 组外引用与跨组部分共享：真实规划后物理并集估算不得重复扣除或误删。
    let repo = init_repo(base, "group-repo");
    let gw1 = create_ws(&engine, &repo, "g1");
    let gw2 = create_ws(&engine, &repo, "g2");
    let ga = gw1.join("same-a.bin");
    let gb = gw2.join("same-b.bin");
    write_pattern(&ga, 16384, 51);
    write_pattern(&gb, 16384, 51);
    // 两个候选各自另有一个组外副本，仅首簇发生写时复制。无论选谁作主本，
    // 另外三个簇仍被组外文件引用，范围内只能减少一个簇。
    for (src, dir, byte) in [(&ga, &gw1, 91u8), (&gb, &gw2, 92u8)] {
        let peer = dir.join("peer.bin");
        engine
            .clone_path(src, &peer)
            .mode(CloneMode::Clone)
            .run()
            .unwrap();
        let mut f = fs::OpenOptions::new().write(true).open(&peer).unwrap();
        f.write_all(&[byte; 4096]).unwrap();
        f.sync_all().unwrap();
    }
    let plan_g = engine
        .plan_dedup(&DedupOptions::new(DedupScope::Project {
            repo: repo.clone(),
            project: Some(ws_project(&gw1)),
        }))
        .expect("组外引用规划失败");
    assert_eq!(plan_g.summary.planned_clone_bytes, 16384);
    assert_eq!(plan_g.summary.estimated_reclaimable_bytes, 4096);
    assert_eq!(plan_g.content_groups[0].estimated_reclaimable_bytes, 4096);
    let est = &plan_g.volume_estimates[0];
    assert_eq!(
        est.mapped_union_bytes - est.simulated_mapped_union_bytes,
        est.estimated_reclaimable_bytes
    );
    assert_eq!(
        plan_g.summary.estimated_reclaimable_bytes,
        est.estimated_reclaimable_bytes
    );
    // 只读不变：所有候选文件内容保持不变。
    assert_eq!(hash(&ga), hash(&gb));
    let _ = home;
}

#[test]
#[ignore = "仅在显式指定的独立 ReFS 测试目录和隔离登记目录运行"]
fn offline_clone_preserves_files_and_respects_leases() {
    let _guard = env_lock();
    let home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    let repo = init_repo(base, "repo");
    workspace::init(&repo, Some(&base.join("mgmt")), false).unwrap();
    let a = create_ws(&engine, &repo, "a");
    let b = create_ws(&engine, &repo, "b");
    let project = ws_project(&a);
    fs::create_dir(a.join("nested")).unwrap();
    let files = [
        a.join("nested/a.bin"),
        b.join("b.bin"),
        a.join("c.bin"),
        b.join("d.bin"),
    ];
    for (i, path) in files.iter().enumerate() {
        write_pattern(path, if i < 2 { 16384 + 123 } else { 8192 }, 11);
    }
    let digests = files.iter().map(|p| hash(p)).collect::<Vec<_>>();
    let opts = DedupOptions::new(DedupScope::Project {
        repo: repo.clone(),
        project: Some(project.clone()),
    });
    let before = engine.plan_dedup(&opts).unwrap();
    assert_eq!(before.summary.planned_clone_bytes, 24576);
    let lease =
        workspace::acquire_lease_by_id(&before.scope.roots[0].workspace_id, "fixture", "busy")
            .unwrap();
    assert_eq!(
        engine.execute_dedup_offline(&opts).unwrap_err().code,
        "WORKSPACE_IN_USE"
    );
    lease.release().unwrap();
    let cancelled = yugfs_core::CancelToken::default();
    cancelled.cancel();
    let err = engine
        .execute_dedup_offline(&opts.clone().cancel(cancelled))
        .unwrap_err();
    assert_eq!(err.code, "CANCELLED");
    assert_eq!(err.data.unwrap()["dryRun"], false);

    // 已有写者时允许只读分析，执行器必须跳过两个目标。
    let writers: Vec<_> = files
        .iter()
        .map(|path| fs::OpenOptions::new().write(true).open(path).unwrap())
        .collect();
    let busy = engine.execute_dedup_offline(&opts).unwrap();
    assert_eq!(busy.summary.planned_clone_bytes, 24576);
    let skipped = busy.execution.unwrap();
    assert_eq!(skipped.cloned_bytes, 0);
    assert_eq!(skipped.skipped.len(), 2);
    assert!(skipped.skipped.iter().all(|s| s.reason == "FILE_IN_USE"));
    drop(writers);

    #[cfg(not(feature = "fault-injection"))]
    let expected = 24576;
    #[cfg(feature = "fault-injection")]
    let expected = {
        use yugfs_core::fault::{self, FaultKind};
        let _fault = fault::after("storage.duplicate_range", 1, FaultKind::DiskFull);
        let err = engine.execute_dedup_offline(&opts).unwrap_err();
        assert_eq!(err.code, "DISK_FULL", "{err:?}");
        let data = err.data.unwrap();
        assert_eq!(data["execution"]["ranges"].as_array().unwrap().len(), 1);
        let done = data["execution"]["newlySharedBytes"].as_u64().unwrap();
        assert!(done > 0 && done < 24576);
        24576 - done
    };
    let repo_s = repo.to_string_lossy();
    let (code, json, out, err) = run_cli(
        base,
        home.path(),
        &[
            "--json",
            "dedup",
            "--repo",
            &repo_s,
            "--project",
            &project,
            "--execute",
            "--offline",
        ],
    );
    assert_eq!(code, 0, "{out} {err}");
    let data = &json.unwrap()["data"];
    assert_eq!(data["execute"], true);
    assert_eq!(
        data["execution"]["clonedBytes"], expected,
        "{}",
        data["execution"]
    );
    assert_eq!(data["execution"]["newlySharedBytes"], expected);
    assert_eq!(files.iter().map(|p| hash(p)).collect::<Vec<_>>(), digests);
    let again = engine.execute_dedup_offline(&opts).unwrap();
    assert_eq!(again.execution.unwrap().cloned_bytes, 0);
    for old in before.files {
        let new = again.files.iter().find(|f| f.path == old.path).unwrap();
        assert_eq!(
            (
                &old.file_id,
                old.logical_bytes,
                old.last_write_time,
                old.change_time,
                old.attrs
            ),
            (
                &new.file_id,
                new.logical_bytes,
                new.last_write_time,
                new.change_time,
                new.attrs
            )
        );
    }
    fs::write(&files[0], b"changed").unwrap();
    assert_eq!(hash(&files[1]), digests[1]);
}

#[cfg(feature = "fault-injection")]
#[test]
#[ignore = "仅限隔离 ReFS 测试卷"]
fn interrupted_clone_resumes_at_unshared_ranges() {
    use std::io::{Seek, SeekFrom};
    use yugfs_core::fault::{self, FaultKind};
    let _guard = env_lock();
    let _home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    let repo = init_repo(base, "partial");
    workspace::init(&repo, Some(&base.join("mgmt")), false).unwrap();
    let a = create_ws(&engine, &repo, "src");
    let b = create_ws(&engine, &repo, "dst");
    let src = a.join("sample.bin");
    let dst = b.join("sample.bin");
    write_pattern(&src, 5 * 4096, 63);
    let digest = hash(&src);
    engine
        .clone_path(&src, &dst)
        .mode(CloneMode::Clone)
        .run()
        .unwrap();
    // 两端写时复制，保留中间三个共享簇。
    let bytes = fs::read(&src).unwrap();
    let mut file = fs::OpenOptions::new().write(true).open(&dst).unwrap();
    for offset in [0usize, 16384] {
        file.seek(SeekFrom::Start(offset as u64)).unwrap();
        file.write_all(&bytes[offset..offset + 4096]).unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    let opts = DedupOptions::new(DedupScope::Project {
        repo,
        project: Some(ws_project(&a)),
    });
    assert_eq!(engine.plan_dedup(&opts).unwrap().planned_clones.len(), 2);
    let guard = fault::after("storage.duplicate_range", 1, FaultKind::DiskFull);
    let e = engine.execute_dedup_offline(&opts).unwrap_err();
    drop(guard);
    assert_eq!(e.code, "DISK_FULL");
    let data = e.data.unwrap();
    assert_eq!(data["execution"]["newlySharedBytes"], 4096);
    assert_eq!(data["execution"]["ranges"][0]["offset"], 0);
    assert_eq!(hash(&src), digest);
    assert_eq!(hash(&dst), digest);
    let report = engine
        .execute_dedup_offline(&opts)
        .unwrap()
        .execution
        .unwrap();
    assert_eq!(report.cloned_bytes, 4096);
    assert_eq!(report.ranges[0].offset, 16384);
    assert_eq!(hash(&dst), digest);
}

#[test]
#[ignore = "仅在隔离的 ReFS 工作空间与临时 HOME 运行"]
fn incremental_index_and_resource_limits() {
    use yugfs_core::dedup::IndexMode;
    let _guard = env_lock();
    let home = prepare_isolated_home();
    let temp = sandbox();
    let engine = Engine::new();
    let repo = init_repo(temp.path(), "repo");
    workspace::init(&repo, Some(&temp.path().join("mgmt")), false).unwrap();
    let ws = create_ws(&engine, &repo, "cache");
    let a = ws.join("a.bin");
    let b = ws.join("b.bin");
    let c = ws.join("c.bin");
    for p in [&a, &b, &c] {
        write_pattern(p, 16384, 11);
    }
    let mut opts = DedupOptions::new(DedupScope::Workspaces {
        repo: repo.clone(),
        project: None,
        targets: vec![ws.display().to_string()],
    });
    opts.limits.threads = 2;
    let plan = |o: &DedupOptions| engine.plan_dedup(o).unwrap();
    let cold = plan(&opts);
    assert_eq!(cold.summary.hash_read_bytes, 3 * (8192 + 16384));
    let warm = plan(&opts);
    assert_eq!(warm.summary.hash_read_bytes, 0, "{:?}", warm.warnings);
    assert_eq!(warm.summary.full_hash_hits, 3);
    let mut uncached = opts.clone();
    uncached.index = IndexMode::Disabled;
    assert_eq!(warm.planned_clones, plan(&uncached).planned_clones);
    let db = fs::read_dir(home.path().join("dedup"))
        .unwrap()
        .flatten()
        .map(|f| f.path())
        .find(|p| p.extension().is_some_and(|e| e == "sqlite"))
        .unwrap();
    let open = || rusqlite::Connection::open(&db).unwrap();
    let count = || {
        open()
            .query_row("SELECT count(*) FROM files WHERE size=16384", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    assert_eq!(count(), 3);
    // 子进程在事务中退出，下一次分析必须读到上次提交的记录。
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "interrupt_index_write", "--ignored"])
        .env("YUGFS_TEST_INDEX", &db)
        .status()
        .unwrap();
    assert_eq!(child.code(), Some(71));
    assert_eq!(plan(&opts).summary.hash_read_bytes, 0);
    // 模拟 FileId 再用、算法变更与上次执行中断。
    for change in ["created=created-1", "version=0", "status='pending'"] {
        open()
            .execute(
                &format!("UPDATE files SET {change} WHERE path LIKE '%a.bin'"),
                [],
            )
            .unwrap();
        assert_eq!(plan(&opts).summary.hash_read_bytes, 8192 + 16384);
    }
    let renamed = ws.join("renamed.bin");
    fs::rename(&a, &renamed).unwrap();
    let after = plan(&opts);
    assert_eq!(after.planned_clones, plan(&uncached).planned_clones);
    assert_eq!(
        open()
            .query_row(
                "SELECT count(*) FROM files WHERE path LIKE '%renamed.bin'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
    write_pattern(&c, 16384, 22);
    let changed = plan(&opts);
    assert_eq!(changed.summary.hash_read_bytes, 8192);
    assert_eq!(changed.planned_clones, plan(&uncached).planned_clones);
    // 模拟格式正确但内容错误的缓存，写前比较仍须拦住不同内容。
    let original = hash(&c);
    open()
        .execute_batch(
            "UPDATE files SET
        quick=(SELECT quick FROM files WHERE path LIKE '%b.bin'),
        full_hash=(SELECT full_hash FROM files WHERE path LIKE '%b.bin')
        WHERE path LIKE '%c.bin'",
        )
        .unwrap();
    let guarded = engine
        .execute_dedup_offline(&opts)
        .unwrap()
        .execution
        .unwrap();
    assert!(
        guarded
            .skipped
            .iter()
            .any(|s| s.reason == "SCANNED_FILE_CHANGED")
    );
    assert_eq!(hash(&c), original);
    assert_eq!(hash(&renamed), hash(&b));
    // 恢复两份独立的相同文件，让后面的预算测试仍有待克隆区间。
    write_pattern(&b, 16384, 11);
    plan(&opts);
    fs::remove_file(&c).unwrap();
    // 遍历期间的共享冲突不能让缺失项被误清理。
    {
        use std::os::windows::fs::OpenOptionsExt;
        let _busy = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&b)
            .unwrap();
        assert!(!plan(&opts).summary.complete);
        assert_eq!(count(), 3);
        let mut partial = opts.clone();
        partial.index = IndexMode::Rebuild;
        assert!(!plan(&partial).summary.complete);
        assert_eq!(count(), 3);
    }
    let mut interrupted = opts.clone();
    interrupted.index = IndexMode::Rebuild;
    interrupted.limits.read_bytes = 1;
    assert_eq!(
        engine.plan_dedup(&interrupted).unwrap_err().code,
        "READ_BUDGET_EXCEEDED"
    );
    assert_eq!(count(), 3);
    let mut limited = opts.clone();
    limited.limits.read_bytes = 0;
    assert_eq!(
        engine.execute_dedup_offline(&limited).unwrap_err().code,
        "READ_BUDGET_EXCEEDED"
    );
    assert_eq!(plan(&opts).summary.planned_clone_bytes, 16384);
    assert_eq!(count(), 2);
    let lock = open();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let fallback = plan(&opts);
    assert!(fallback.warnings.iter().any(|w| w.contains("索引不可用")));
    assert_eq!(fallback.summary.hash_read_bytes, 2 * (8192 + 16384));
    drop(lock);
    fs::write(&db, b"broken sqlite").unwrap();
    assert!(
        plan(&opts)
            .warnings
            .iter()
            .any(|w| w.contains("索引不可用"))
    );
    let mut rebuild = opts.clone();
    rebuild.index = IndexMode::Rebuild;
    assert_eq!(plan(&rebuild).summary.hash_read_bytes, 2 * (8192 + 16384));
    assert_eq!(plan(&opts).summary.hash_read_bytes, 0);
    for (arg, err) in [
        ("--timeout-ms", "TIMEOUT"),
        ("--memory-limit-bytes", "MEMORY_BUDGET_EXCEEDED"),
        ("--read-budget-bytes", "READ_BUDGET_EXCEEDED"),
    ] {
        let (code, json, _, _) = run_cli(
            &ws,
            home.path(),
            &["dedup", "--no-index", arg, "0", "--json"],
        );
        assert_eq!(code, 1);
        let data = json.unwrap();
        assert_eq!(data["error"]["code"], err, "{data}");
        assert_eq!(data["data"]["partial"], true);
        assert_eq!(data["data"]["remainingScope"]["repo"], ".");
    }
    limited.limits.read_bytes = 4 * 16384;
    let run = engine
        .execute_dedup_offline(&limited)
        .unwrap()
        .execution
        .unwrap();
    assert_eq!(run.verification_read_bytes, 4 * 16384);
    assert_eq!(run.cloned_bytes, 16384);
    let again = plan(&opts);
    assert_eq!(again.summary.hash_read_bytes, 0);
    assert_eq!(again.summary.planned_clone_bytes, 0);
    assert_eq!(hash(&renamed), hash(&b));
}

#[test]
#[ignore = "增量索引测试专用子进程"]
fn interrupt_index_write() {
    let Some(path) = std::env::var_os("YUGFS_TEST_INDEX") else {
        return;
    };
    let db = rusqlite::Connection::open(path).unwrap();
    db.execute_batch("PRAGMA cache_size=1; BEGIN IMMEDIATE; UPDATE files SET version=-1;")
        .unwrap();
    std::process::exit(71);
}

#[cfg(feature = "experimental-hybrid")]
#[test]
#[ignore = "需要隔离 ReFS 卷"]
fn hybrid_excludes_whole_duplicates_and_preserves_shifted_blocks_and_tail() {
    let _guard = env_lock();
    let _home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    let repo = init_repo(base, "repo");
    workspace::init(&repo, Some(&base.join("mgmt")), false).unwrap();
    let dir = create_ws(&engine, &repo, "blocks");
    let mut opts = DedupOptions::new(DedupScope::Project {
        repo,
        project: Some(ws_project(&dir)),
    });
    opts.hybrid = true;
    const BLOCK: usize = 65536;
    let paths = ["a", "b", "c", "d"].map(|name| dir.join(name));
    for (path, blocks) in paths.iter().zip([
        &[1, 2, 3, 4, 5][..],
        &[1, 2, 3, 4, 5],
        &[1, 2, 9, 4, 5],
        &[8, 1, 2, 3, 4, 5],
    ]) {
        let mut f = File::create(path).unwrap();
        for byte in blocks {
            f.write_all(&vec![*byte; BLOCK]).unwrap();
        }
        f.write_all(&[42; 123]).unwrap();
        f.sync_all().unwrap();
    }
    let digests = paths.each_ref().map(|p| hash(p));
    let before = engine.plan_dedup(&opts).unwrap();
    let h = before.hybrid.unwrap();
    assert_eq!(h.whole_file_bytes, 5 * BLOCK as u64);
    assert_eq!(h.additional_bytes, 9 * BLOCK as u64, "{h:#?}");
    assert_eq!(h.planned_calls, 3, "{h:#?}");
    let mut limited = opts.clone();
    limited.limits.read_bytes = BLOCK as u64;
    let failure = engine.plan_dedup(&limited).unwrap_err();
    assert_eq!(failure.code, "READ_BUDGET_EXCEEDED");
    let data = failure.data.unwrap();
    assert_eq!(data["hybrid"]["hashReadBytes"], BLOCK);
    assert!(data.get("execution").is_none());
    assert!(h.ranges.iter().any(|r| r.source_offset != r.target_offset));
    assert_eq!(paths.each_ref().map(|p| hash(p)), digests);
    let after = engine.execute_dedup_offline(&opts).unwrap();
    let e = after.execution.unwrap();
    let actual = after.hybrid.as_ref().unwrap();
    assert_eq!(actual.actual_calls, 3);
    assert_eq!(actual.remaining_calls, 0);
    assert_eq!(actual.confirmed_bytes, h.additional_bytes);
    assert_eq!(e.newly_shared_bytes, h.total_bytes, "{e:#?}");
    assert!(e.skipped.is_empty());
    assert!(
        after
            .hybrid
            .unwrap()
            .ranges
            .iter()
            .all(|r| r.actual_extents.is_some())
    );
    assert_eq!(paths.each_ref().map(|p| hash(p)), digests);
    let again = engine.execute_dedup_offline(&opts).unwrap();
    assert!(
        !again.warnings.iter().any(|w| w.contains("索引不可用")),
        "{:?}",
        again.warnings
    );
    assert_eq!(again.hybrid.unwrap().planned_calls, 0);
    assert_eq!(again.execution.unwrap().cloned_bytes, 0);
}

#[cfg(all(feature = "experimental-hybrid", feature = "fault-injection"))]
#[test]
#[ignore = "需要隔离 ReFS 卷"]
fn hybrid_retries_only_independent_sources_and_resumes_after_partial_write() {
    use yugfs_core::fault::{self, FaultKind};
    let _guard = env_lock();
    let _home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    let repo = init_repo(base, "repo");
    workspace::init(&repo, Some(&base.join("mgmt")), false).unwrap();
    let dir = create_ws(&engine, &repo, "blocks");
    let mut opts = DedupOptions::new(DedupScope::Project {
        repo,
        project: Some(ws_project(&dir)),
    });
    opts.hybrid = true;
    let paths = ["a", "b", "c"].map(|p| dir.join(p));
    for (p, blocks) in paths
        .iter()
        .zip([[1, 1, 2, 3, 4], [5, 6, 7, 8, 9], [1, 5, 2, 6, 0]])
    {
        let mut f = File::create(p).unwrap();
        for byte in blocks {
            f.write_all(&vec![byte; 65536]).unwrap();
        }
        f.sync_all().unwrap();
    }
    let digests = paths.each_ref().map(|p| hash(p));
    let expected = engine.plan_dedup(&opts).unwrap().hybrid.unwrap();
    assert_eq!(expected.planned_calls, 4);
    let guard = fault::once("storage.duplicate_range", FaultKind::IoError(347));
    let limit = engine.execute_dedup_offline(&opts).unwrap();
    drop(guard);
    assert_eq!(limit.hybrid.unwrap().ranges[0].source_offset, 65536);
    assert_eq!(limit.execution.unwrap().newly_shared_bytes, 4 * 65536);
    assert_eq!(paths.each_ref().map(|p| hash(p)), digests);
    // 重写目标后只给一次提交机会。主本中没有第二个值为 5 的独立块。
    let data = fs::read(&paths[2]).unwrap();
    let mut f = File::create(&paths[2]).unwrap();
    f.write_all(&data).unwrap();
    f.sync_all().unwrap();
    drop(f);
    let guard = fault::after("storage.duplicate_range", 1, FaultKind::IoError(347));
    let partial = engine
        .execute_dedup_offline(&opts)
        .unwrap()
        .execution
        .unwrap();
    drop(guard);
    assert_eq!(partial.newly_shared_bytes, 65536);
    assert_eq!(partial.skipped[0].reason, "reference-limit");
    let guard = fault::after("storage.duplicate_range", 1, FaultKind::DiskFull);
    let failure = engine.execute_dedup_offline(&opts).unwrap_err();
    drop(guard);
    assert_eq!(
        failure.data.unwrap()["execution"]["newlySharedBytes"],
        65536
    );
    let resumed = engine.execute_dedup_offline(&opts).unwrap();
    assert_eq!(resumed.execution.unwrap().newly_shared_bytes, 2 * 65536);
    assert_eq!(paths.each_ref().map(|p| hash(p)), digests);
}

#[cfg(all(feature = "experimental-hybrid", feature = "fault-injection"))]
#[test]
#[ignore = "需要隔离 ReFS 卷"]
fn hybrid_saturated_source_is_not_retried_for_the_next_target() {
    use yugfs_core::fault::{self, FaultKind};
    let _guard = env_lock();
    let _home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    let repo = init_repo(base, "repo");
    workspace::init(&repo, Some(&base.join("mgmt")), false).unwrap();
    let dir = create_ws(&engine, &repo, "blocks");
    let mut opts = DedupOptions::new(DedupScope::Project {
        repo,
        project: Some(ws_project(&dir)),
    });
    opts.hybrid = true;
    for (name, byte) in [("a", 1), ("b", 2), ("c", 3)] {
        let mut f = File::create(dir.join(name)).unwrap();
        f.write_all(&vec![42; 65536]).unwrap();
        f.write_all(&vec![byte; 3 * 65536]).unwrap();
        f.sync_all().unwrap();
    }
    let guard = fault::once("storage.duplicate_range", FaultKind::IoError(347));
    let result = engine.execute_dedup_offline(&opts).unwrap();
    drop(guard);
    let h = result.hybrid.unwrap();
    assert_eq!(h.planned_calls, 2);
    assert_eq!(h.actual_calls, 2);
    assert_eq!(h.remaining_calls, 1);
    assert_eq!(h.confirmed_bytes, 65536);
    assert_eq!(h.ranges[1].source, h.ranges[0].target);
    assert_eq!(
        result.execution.unwrap().skipped[0].reason,
        "reference-limit"
    );
}

#[test]
#[ignore = "需要隔离 ReFS 卷和临时统计目录"]
fn dedup_history_keeps_confirmations_separate_from_latest_mapping() {
    let _guard = env_lock();
    let home = prepare_isolated_home();
    let temp = sandbox();
    let base = temp.path();
    let engine = Engine::new();
    let repo = init_repo(base, "repo");
    workspace::init(&repo, Some(&base.join("mgmt")), false).unwrap();
    let a = create_ws(&engine, &repo, "left");
    let b = create_ws(&engine, &repo, "right");
    let cli = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_yugfs"))
            .current_dir(&repo)
            .env("YUGFS_HOME", home.path())
            .env("YUGFS_STATS", "on")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(out.status.success() && v["success"] == true, "{v}");
        v["data"].clone()
    };
    let run = || {
        cli(&[
            "dedup",
            "--workspace",
            a.to_str().unwrap(),
            "--workspace",
            b.to_str().unwrap(),
            "--execute",
            "--offline",
        ])
    };
    let src = a.join("artifact");
    let dst = b.join("artifact");
    write_pattern(&src, 65536, 21);
    write_pattern(&dst, 65536, 21);
    let first = run();
    assert_eq!(first["execution"]["newlySharedBytes"], 65536);
    assert_eq!(first["persisted"], true, "{}", first["warnings"]);
    let id = first["operationId"].as_str().unwrap();
    let detail = cli(&["stats", "dedup", "--id", id]);
    assert_eq!(detail["totalCount"], 1, "{detail}");
    let m = &detail["items"][0]["metrics"];
    assert_eq!(m["newlySharedBytes"], 65536, "{m}");
    assert_eq!(
        m["volumeSamples"][0]["mappedPhysicalDeltaBytes"], -65536,
        "{m}"
    );
    assert!(
        m["volumeSamples"][0]["volumeFreeDeltaBytes"].is_number(),
        "{m}"
    );
    assert!(m["resources"]["processPeakWorkingSetBytes"].is_number());
    assert_eq!(m["fullHashCandidates"], 2);
    assert_eq!(m["volumeSamples"][0]["unallocatedOrDelayedDeltaBytes"], 0);
    assert_eq!(
        cli(&["stats", "dedup", "--repo", repo.to_str().unwrap()])["totalCount"],
        1
    );
    let ws = m["workspaceIds"][0].as_str().unwrap();
    write_pattern(&dst, 65536, 21);
    assert_eq!(run()["execution"]["newlySharedBytes"], 65536);
    let page = cli(&["stats", "dedup", "--workspace", ws, "--limit", "1"]);
    assert_eq!(page["totalCount"], 2);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["totals"]["cumulativeNewlySharedBytes"], 131072);
    assert_eq!(
        page["latestByScope"][0]["mappedSharedBytes"],
        m["mappedSharedBytes"]
    );
    write_pattern(&dst, 65536, 22);
    let _ = run();
    let latest = cli(&["stats", "dedup"]);
    assert_eq!(latest["totals"]["cumulativeNewlySharedBytes"], 131072);
    assert_eq!(
        latest["latestByScope"][0]["mappedSharedBytes"]
            .as_u64()
            .unwrap()
            + 65536,
        m["mappedSharedBytes"].as_u64().unwrap()
    );
}
