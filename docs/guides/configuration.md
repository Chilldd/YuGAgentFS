# 配置规范与 Rust Library 集成指南

本文介绍项目级声明文件 `.yug-workspace.toml` 的完整语法与安全规则，以及如何在 Rust 项目中直接集成 `yugfs-core`。

---

## 1. `.yug-workspace.toml` 配置规范

可在 Git 仓库根目录放置 `.yug-workspace.toml`，用于声明多项目任务、受控缓存目录、排除规则和兼容性要求。

> [!IMPORTANT]
> **必须显式授权**：`yugfs` 默认不信任仓库内配置。只有命令行显式传入 `--trust-config`（或 Rust API 设置 `trust_config = true`）时，才会加载目标提交树中的 `.yug-workspace.toml`。配置仅声明数据，**不授予执行任何命令的权限**。

### 1.1 完整配置示例

```toml
version = 1

[workspace]
profiles = ["rust", "nodejs", "dotnet"]
tasks = ["rust-custom", "web"]

[storage]
mode = "auto"                # standard | lightweight | cached-copy | auto
fallback = ["standard"]
allow_data_copy = false

[baseline]
selection = "explicit"
version = "release-v1"

[exclude]
paths = ["**/logs/**", "**/.vite/**"]

[[task]]
id = "rust-custom"
root = "."
command = ["cargo", "build", "--release", "--target-dir", "custom-target"]
inherit = ["custom-target"]
required = true
exclude = ["**/tmp/**"]
compatibility = ["platform", "lock_graph", "flags"]
activity = ["managed_writer", "cargo_profile_lock"]

[[task]]
id = "web"
root = "frontend"
command = ["pnpm", "install"]
inherit = ["node_modules"]
required = false

[[task]]
id = "api"
root = "backend"
command = ["dotnet", "build", "Projects.sln"]
inherit = []
compatibility = ["sdk", "tfm", "project_graph"]
activity = ["managed_writer"]
```

### 1.2 字段说明

| 段 / 字段 | 说明 |
|---|---|
| `version` | 必填，固定为 `1`；未知版本或未知字段直接报配置错误 |
| `[workspace].profiles` | 声明项目启用的技术栈轮廓（如 `rust`、`nodejs`、`dotnet`） |
| `[workspace].tasks` | 默认选中的任务 ID 列表（可被 CLI `--task` 覆盖） |
| `[storage]` | 默认存储模式（`mode`）、允许的回退（`fallback`）与是否允许物理复制（`allow_data_copy`） |
| `[baseline]` | 基线选择策略（`selection`）与默认基线标识（`version`） |
| `[exclude].paths` | 相对仓库根的全局排除 glob 模式（使用 `/`，`*` 匹配单分量内字符，`**` 匹配零或多个分量） |
| `[[task]].id` | 任务唯一标识 |
| `[[task]].root` | 任务工作目录（相对仓库根） |
| `[[task]].command` | 用于匹配受支持的已知命令入口（不直接执行），如 `cargo build`（支持 `--release` 与 `--target-dir`）、`node scripts/nsh.mjs build`、`npm ci`/`npm run build`、`pnpm install`/`pnpm run build`、`yarn install`/`yarn build`、`dotnet build`/`restore` |
| `[[task]].inherit` | 相对 `task.root` 的候选缓存目录列表；空数组 `[]` 表示不继承 |
| `[[task]].required` | 为 `true` 时，该任务缓存不满足将导致创建失败；为 `false` 时在 `auto` 模式下可跳过并提示 |
| `[[task]].exclude` | 任务级额外排除 glob 规则（与全局排除取并集） |
| `[[task]].compatibility` | 兼容性校验维度，如 `toolchain`、`platform`、`lock_graph`、`flags`、`sdk`、`tfm`、`project_graph`、`install_options` |
| `[[task]].activity` | 活跃写入探测项，如 `managed_writer`（受管写锁）、`cargo_profile_lock`（`.cargo-lock`） |

### 1.3 优先级与安全硬红线

1. **配置优先级（从低到高）**：内置默认 → 自动检测 → 受信 `.yug-workspace.toml` → 显式 CLI / API 参数。
2. **安全规则高于一切**：
   - 敏感路径（`.git`、`.env`、`.env.*`、密钥及未知凭据流）**永远硬拒绝**，配置文件无法将其纳入 `inherit`；
   - 禁止盘符、设备路径、UNC、`..`、ADS、保留名及含糊尾点/空格；
   - 同卷 ReFS 约束不可通过配置绕过；
   - 缓存路径与目标提交中受 Git 跟踪的文件冲突时立即中止，绝不覆盖源码。
3. **pnpm 特殊说明**：默认建议原生 `pnpm install`；仅当受信配置显式声明 `inherit = ["node_modules"]` 时，引擎才启用受控内部目录 Junction 重建与 `.modules.yaml` / `.pnpm-workspace-state-v1.json` 路径修正。

---

## 2. Rust Library (`yugfs-core`) 集成指南

上层 Rust 应用只需依赖 `crates/core`（`yugfs-core`），无需引入 CLI 参数解析依赖。`yugfs-core` 提供同步接口（内部多线程执行，不依赖 Tokio/async 运行时），且不对外暴露任何 Win32 句柄或 IOCTL 细节。

### 2.1 底层块克隆与能力探测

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

### 2.2 工作空间与 Baseline API

`Engine` 同时暴露完整的工作空间和基线管理入口，参数结构体均位于 `yugfs_core::workspace`：

| 用例 | Rust API 入口 | 参数类型 |
|---|---|---|
| 初始化管理根 | `workspace::init(repo, root, dry_run)` | `&Path`, `Option<&Path>`, `bool` |
| 工作空间预览 / 创建 | `engine.plan_workspace(&opts)` / `engine.create_workspace(&opts)` | `workspace::Options` |
| 工作空间查询 / 详情 | `engine.list_workspaces(&opts)` / `engine.workspace_info(&opts)` | `ListOptions` / `InfoOptions` |
| 工作空间移除 / 恢复 | `engine.remove_workspace(&opts)` / `engine.recover_workspaces(&opts)` | `RemoveOptions` / `RecoverOptions` |
| 基线预览 / 发布 | `engine.plan_baseline(&opts)` / `engine.create_baseline(&opts)` | `BaselineCreateOptions` |
| 基线查询 / 详情 | `engine.list_baselines(&opts)` / `engine.baseline_info(&opts)` | `BaselineListOptions` / `BaselineInfoOptions` |
| 基线移除 / 淘汰 / 恢复 | `engine.remove_baseline(&opts)` / `engine.prune_baselines(&opts)` / `engine.recover_baselines(&opts)` | `BaselineRemoveOptions` / `BaselinePruneOptions` / `BaselineRecoverOptions` |
| 受管工作卷管理 | `volume::list()` / `volume::info(id)` / `volume::create(root, bytes)` / `volume::mount(id)` | 见 `yugfs_core::volume` |

### 2.3 错误处理与取消约定

- 所有接口统一返回 `yugfs_core::Result<T>`，错误类型 `yugfs_core::Error` 包含稳定 `code`、`stage`、`message`、`path`、`os_code`，并可通过 `err.exit_code()` 映射至标准退出码。
- 多任务共享同一个 `Engine` 实例的复制线程预算，避免并发创建工作空间时瞬时线程数失控。
- 通过 `CancelToken::cancel()` 可从其他线程安全请求中断；若发布已完成才收到取消，引擎将保留完整已发布结果，不执行回滚删除。
