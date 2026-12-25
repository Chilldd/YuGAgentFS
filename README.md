# YuG-Agents-FS

面向 Coding Agent 和本地开发者的 **Windows ReFS 轻量化工作空间引擎**。

**核心分工**：Git 负责源码检出与分支隔离，Windows ReFS 块克隆提供写时复制物理块共享，构建工具自行判断缓存有效性；`yugfs` 负责受管 ReFS 工作卷、受控缓存继承、不可变基线（Baseline）与工作空间全生命周期安全管理。

> 当前状态：已完成 M1（存储引擎与受管卷）、M2（Git 工作空间与 Project Profiles）与 M3（生命周期/异常恢复、不可变 Baseline、稀疏文件、pnpm 恢复、Cargo 树内硬链接 CoW 拆分与运维诊断）。适用于 Windows 11 + ReFS（物理 Dev Drive 或受管动态 VHDX），仅用于可信、可丢弃的本地仓库与配置。

---

## 核心特性

- **极速派生与物理块共享**：基于 Win32 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 按实测簇大小块克隆构建缓存，写入、删除与 `cargo clean` 完全隔离。
- **不可变 Baseline 并发分发**：从已停写来源发布只读基线，支持多 Agent 并发持读锁派生独立工作空间，自动校验树签名与 `BuildFacts` 兼容性。
- **多技术栈智能识别**：零副作用扫描 Rust、NSH、Node/npm、pnpm、.NET 及常见 P2 技术栈；自动对受控 Cargo / NSH `target` 内的闭环多硬链接执行 CoW 拆分。
- **Windows 原生受管工作卷**：Rust 直调 Win32 + WMI 创建动态 VHDX、格式化 ReFS 并目录挂载（无需独立盘符）；支持 `--auto-mount` / `volume automount` 原生注册 Windows 开机自动挂载任务，日常操作普通用户可用。
- **严格安全边界与可恢复性**：逐级句柄锚定防换链，硬拒绝 `.git`/`.env*`/敏感路径与目录嵌套；支持 `--dry-run`、`Ctrl+C`/`Ctrl+Break` 取消、`workspace/baseline recover` 安全清理。
- **可编程 CLI + Rust Library**：20 个子命令全部支持版本化 `--json` 输出与稳定退出码；`yugfs-core` 提供同步 Rust API，并提供 `baseline apply` 与外部 Worktree 编排工具（如 T3 Code）无缝集成。

---

## 快速选型建议

| 开发场景 | 推荐用法 | 说明 |
|---|---|---|
| **Rust + `huacnlee/cargo`** | `yugfs workspace create`（默认 `standard`） | 直接复用全局 `$CARGO_HOME/targets/`，43 crate 项目新空间首次热编 **134 ms**、双空间真并发互不冲突 |
| **官方 Cargo / NSH / `--target-dir`** | `baseline create --mode lightweight` + `workspace create --baseline <id>` | 43 crate 项目冷编 36.3 s → 捕获基线 0.73 s（99.85% 块克隆）→ 派生 0.53 s → 改码重编 **1.4 s** |
| **Node / npm / pnpm** | 默认 `standard`；大型/离线项目可显式继承 `node_modules` | pnpm 显式开启后自动重建内部目录 Junction 并修正 `.modules.yaml` 等路径 |
| **.NET / Maven / Gradle / Python / CMake / Go** | `standard` + 原生包管理/构建缓存 | 自动发现项目并给出建议命令，避免构建产物绝对路径残留 |

---

## 快速上手

### 1. 构建与环境检查

环境要求：Windows 11 + ReFS（已有 Dev Drive 或通过 `volume create` 新建）、`PATH` 中的 Git、官方 Rust 工具链（已验证 1.96.0）。

```powershell
cargo test --workspace --locked
cargo build --release --locked

# 检查当前卷块克隆能力、权限、Git 与受管卷状态
.\target\release\yugfs.exe doctor
```

### 2. 准备受管 ReFS 工作卷（已有 ReFS 盘可跳过）

```powershell
# 管理员终端执行一次：创建动态 VHDX 并挂载到 D:\YuG-Workspaces\yugfs.volume（加 --auto-mount 可同步开启开机自动挂载）
yugfs volume create D:\YuG-Workspaces --size 100GB --auto-mount

# 为已有受管卷管理开机自动挂载，或重启后手动恢复挂载（核验身份后重挂，绝不重新格式化）
yugfs volume automount enable <volume-id>
yugfs volume mount <volume-id>
```

### 3. 创建与管理工作空间

在同卷的 Git 主仓目录下运行（普通用户终端即可）：

```powershell
# 预览与创建默认 Standard 工作空间（detached HEAD，不带入未提交修改）
yugfs workspace create --dry-run --json
yugfs workspace create --name login --from dev --new-branch feature/login

# 发布不可变 Baseline 并并发派生带预热缓存的工作空间
yugfs baseline create --name v1 --mode lightweight --task cargo --source . --source-stable --json
yugfs workspace create --name agent-1 --new-branch feat/a --mode lightweight --task cargo --baseline v1

# 查询、安全移除（默认保护未提交修改）与异常恢复
yugfs workspace list --json
yugfs workspace remove agent-1 --dry-run
yugfs workspace recover --dry-run
```

### 4. 独立块克隆与 Rust Library

```powershell
# 作为独立 ReFS 写时复制克隆工具使用
yugfs clone .\src-dir .\dst-dir --mode auto --dry-run --json
```

Rust 调用方只需引用 `crates/core`（`yugfs-core`）：

```rust
use yugfs_core::{CloneMode, Engine, Result};

fn preview() -> Result<()> {
    let engine = Engine::builder().threads(4).build()?;
    let plan = engine.clone_path("crates", "preview").mode(CloneMode::Auto).plan()?;
    println!("{:?}", plan.planned);
    Ok(())
}
```

---

## 文档导航

完整文档已按功能分类整理在 [docs/README.md](docs/README.md)：

| 分类 | 入口文档 | 说明 |
|---|---|---|
| **使用说明** | [快速上手与选型指南](docs/guides/getting-started.md) · [CLI 命令参考](docs/guides/cli-reference.md) · [配置与 Rust 集成](docs/guides/configuration.md) · [日常运维与恢复](docs/guides/operations.md) | 从上手、全命令参数、`.yug-workspace.toml` 到重启重挂、VHDX 压缩与恢复 |
| **功能与规划** | [功能清单](docs/features.md) · [产品需求文档](docs/requirements.md) · [待开发与路线图](docs/roadmap.md) | 全量已实现能力、技术栈矩阵、业务需求与 M4 待办清单 |
| **架构设计** | [总体系统架构](docs/design/architecture.md) · [存储引擎](docs/design/storage-engine.md) · [受管工作卷](docs/design/volume-manager.md) · [Project Profiles](docs/design/project-profiles.md) | 分层架构、代码布局与核心模块详细设计 |
| **Agent Skill** | [skills/yugfs/SKILL.md](skills/yugfs/SKILL.md) | 面向 Coding Agent 的自包含 `yugfs` 操作指南与错误码速查 |
| **开发日志** | [开发日志总索引](docs/work-logs/README.md) | M1、M2、M3 实现落地与真机验收记录 |
| **历史测试归档** | [历史归档总说明](docs/archive/README.md) · [实测数据汇总](docs/archive/benchmarks-summary.md) · [实验脚本与原始数据](benchmarks/README.md) | 产品实测对照、M0 实验报告与原始 PoC 批次归档 |
