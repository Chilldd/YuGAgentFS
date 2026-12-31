# Rust Library（`yugfs-core`）集成指南

上层 Rust 应用只需依赖 `crates/core`（`yugfs-core`），无需引入 CLI 参数解析依赖。`yugfs-core` 提供同步接口（内部多线程执行，不依赖 Tokio/async 运行时），且不对外暴露任何 Win32 句柄或 IOCTL 细节。

## 1 底层块克隆与能力探测

```rust
use yugfs_core::{CancelToken, CloneMode, Engine, Result};

fn clone_directory_example() -> Result<()> {
    let engine = Engine::builder().threads(4).build()?;
    let cancel = CancelToken::default();

    // 1. 探测两路径所在真实卷及能力
    let probe = engine.probe("R:\\Base\\target", "R:\\Agents\\a1\\target")?;
    println!("同卷: {}, 可克隆: {}", probe.same_volume, probe.destination.can_clone());

    // 2. 只读预览（不创建任何目录或文件）
    let request = engine
        .clone_path("R:\\Base\\target", "R:\\Agents\\a1\\target")
        .mode(CloneMode::Auto)
        .cancel_token(cancel.clone())
        .on_progress(|p| eprintln!("{} · {} 个文件", p.stage, p.files));

    let plan = request.plan()?;
    println!("预计克隆 {} B, 读写 {} B", plan.planned.cloned_bytes, plan.planned.written_bytes);

    // 3. 确认后执行（run() 内部会重新预检，不会盲信历史 plan）
    let report = request.run()?;
    println!("已发布: {}", report.published);
    Ok(())
}
```

## 2 工作空间与快照 API

`Engine` 同时暴露完整的工作空间和快照管理入口，参数结构体均位于 `yugfs_core::workspace`：

| 用例 | Rust API 入口 | 参数类型 |
|---|---|---|
| 初始化管理根 | `workspace::init(repo, root, dry_run)` | `&Path`, `Option<&Path>`, `bool` |
| 普通 Git 工作树预览 / 创建 | `engine.plan_workspace(&opts)` / `engine.create_workspace(&opts)` | `workspace::Options` |
| 工作空间查询 / 详情 | `engine.list_workspaces(&opts)` / `engine.workspace_info(&opts)` | `ListOptions` / `InfoOptions` |
| 工作空间移除 / 恢复 | `engine.remove_workspace(&opts)` / `engine.recover_workspaces(&opts)` | `RemoveOptions` / `RecoverOptions` |
| 通用派生预览 / 创建 | `engine.plan_derive(&opts)` / `engine.derive_workspace(&opts)` | `DeriveOptions` |
| 应用到外部工作树 | `engine.apply_state_to_worktree(&opts)` | `ExternalApplyOptions` |
| 快照预览 / 创建 / 恢复 | `engine.plan_snapshot(&opts)` / `engine.create_snapshot(&opts)` / `engine.restore_snapshot(&opts)` | `SnapshotCreateOptions` / `SnapshotRestoreOptions` |
| 受管工作卷管理 | `volume::list()` / `volume::info(id)` / `volume::create(root, bytes)` / `volume::mount(id)` | 见 `yugfs_core::volume` |

## 3 错误处理与取消约定

- 所有接口统一返回 `yugfs_core::Result<T>`，错误类型 `yugfs_core::Error` 包含稳定 `code`、`stage`、`message`、`path`、`os_code`，并可通过 `err.exit_code()` 映射至标准退出码。
- 多任务共享同一个 `Engine` 实例的复制线程预算，避免并发创建工作空间时瞬时线程数失控。
- 通过 `CancelToken::cancel()` 可从其他线程安全请求中断；若发布已完成才收到取消，引擎将保留完整已发布结果，不执行回滚删除。
