# 快速上手与场景选型指南

本文帮助你在 5 分钟内完成环境准备、根据项目技术栈选对模式，并跑通第一个轻量化工作空间。

---

## 1. 环境要求

- **操作系统**：Windows 11（已验证 Build 22631），支持 ReFS 块克隆（推荐使用本地物理 Dev Drive，或使用 `yugfs volume create` 创建动态 ReFS 工作卷）。
- **Git**：已安装并在 `PATH` 中可用（原生 `git worktree` 依赖）。
- **构建工具（仅从源码编译 `yugfs` 时需要）**：官方 Rust 工具链（已验证 1.96.0）。

从源码构建 `yugfs.exe`：

```powershell
cargo build --release --locked
# 可执行文件位于 .\target\release\yugfs.exe，建议将其目录加入 PATH
```

先运行一次环境诊断，检查当前目录所在卷、权限和 Git 状态：

```powershell
yugfs doctor
```

---

## 2. 技术栈与模式选型（先看这张表）

不同构建工具自带的缓存机制差异很大，**并非所有场景都需要克隆本地缓存**。请按你的实际项目选择最省心、最快的方案：

| 你的项目场景 | 推荐 `yugfs` 模式 | 原因与实测效果 |
|---|---|---|
| **纯 Rust + 本机已安装 `huacnlee/cargo`** | `yugfs workspace create`（默认 **`standard`**） | `huacnlee/cargo` 自带 `$CARGO_HOME/targets/` 全局中间产物缓存，本地 `target/` 仅放最终产物。实测 43 crate 项目新工作空间首次构建 **134 ms（50/50 Fresh）**，双工作空间**真并发**改码编译 1.5–2.9 s 且互不覆盖，无需建 Baseline。 |
| **官方 Cargo / NSH / 指定 `--target-dir` 的 Rust 项目** | `baseline create --mode lightweight` + `workspace create --baseline <id>` | 产物全部落在本地 `target/`（含多硬链接 `.exe`/`.rlib`）。`yugfs` 自动校验树内闭环硬链接并按 ReFS CoW 拆分为独立副本。实测 43 crate 项目冷编 36.3 s → 建 Baseline 0.73 s（99.85% 块克隆）→ 创建工作空间 0.53 s → 首次构建 10.6 s（41/43 Fresh）→ 改码重编 1.4 s。 |
| **Node / npm 项目（含 `package-lock.json`）** | `standard`；大型项目可选 `lightweight` / Baseline 继承 `node_modules` | 默认排除 `.vite`、`.cache`；继承后按 `nextActions` 提示核实依赖完整性。 |
| **pnpm Workspace 项目** | 默认 **`standard`** + 原生 `pnpm install`；固定离线场景可在受信配置显式开启 `inherit = ["node_modules"]` | 显式开启后自动重建内部及跨子包目录 Junction 并修正 `.modules.yaml` / `.pnpm-workspace-state-v1.json` 路径，验证零源路径残留。 |
| **.NET 项目（`.csproj` / `.sln` / `.slnx`）** | **`standard`** + 原生 `dotnet restore` / `dotnet build` | 依赖 NuGet 全局缓存，避免 `bin/`、`obj/` 绝对路径残留；双工作空间并发编译完全独立。 |
| **Maven / Gradle / Python / CMake / Go** | **`standard`** | 自动发现项目并给出建议命令，默认关闭缓存继承。 |

> 完整实测数据与对比细节见 [实测数据汇总](../archive/benchmarks-summary.md)。

---

## 3. 完整上手流程

### 第一步：准备 ReFS 工作卷（已有 ReFS 盘可跳过）

如果本机还没有 ReFS 卷（如 Dev Drive），由**管理员终端**在宿主 NTFS 目录下创建一个受管工作卷（无需占用盘符，自动挂载到 `<宿主目录>\yugfs.volume`；推荐附加 `--auto-mount` 开启开机自动挂载，省去重启后手动重挂）：

```powershell
yugfs volume create D:\YuG-Workspaces --size 100GB --auto-mount
```

> 仅 `volume create`、`volume automount enable/disable` 和手动 `volume mount` 需要管理员权限。开启 `--auto-mount` 后，系统重启会自动以 `SYSTEM` 权限恢复挂载，后续所有日常命令均可在**普通用户终端**运行。

将你的主项目放在该 ReFS 卷入口内（例如 `D:\YuG-Workspaces\yugfs.volume\projects\my-app`），因为 Workspace 和 Baseline 要求主仓、基线与所有工作空间位于**同一个 ReFS 卷**。

### 第二步：创建最简单的工作空间（`standard` 模式）

进入主项目目录，先用 `--dry-run` 预览，再正式创建：

```powershell
cd D:\YuG-Workspaces\yugfs.volume\projects\my-app

# 只读预览（查看自动分配路径、识别出的子项目与任务 ID）
yugfs workspace create --dry-run --json

# 创建默认 detached HEAD 工作空间（首次自动在卷入口下初始化 .yug 管理根）
yugfs workspace create

# 指定名称并基于 dev 新建特性分支
yugfs workspace create --name login --from dev --new-branch feature/login

# 检出已有本地分支到指定同卷路径
yugfs workspace create --branch feature/existing --path D:\YuG-Workspaces\yugfs.volume\agents\login
```

如果需要自定义该卷的集中管理根位置，可以在首次创建前显式运行：

```powershell
yugfs init --root D:\YuG-Workspaces\yugfs.volume\.my-yug
```

### 第三步：通过不可变 Baseline 加速多 Agent 并发开发（推荐）

当你使用官方 Cargo、NSH 或大型前端项目，需要创建多个自带预热构建缓存的工作空间时，推荐使用 **Baseline 模式**：

1. **在主仓完成一次干净的构建，并确保构建进程已完全退出（停写）**。
2. **发布不可变 Baseline**（以 Cargo 任务为例）：
   ```powershell
   # 先预览确认将要克隆的任务和目录
   yugfs baseline create --name main-v1 --mode lightweight --task cargo --source . --source-stable --dry-run --json

   # 正式发布（支持 --trust-config 以启用 .yug-workspace.toml）
   yugfs baseline create --name main-v1 --mode lightweight --task cargo --source . --source-stable --json
   ```
3. **从该 Baseline 并发派生多个独立工作空间**（自动持读锁并校验签名与兼容性）：
   ```powershell
   yugfs workspace create --name agent-a --new-branch feat/a --mode lightweight --task cargo --baseline main-v1
   yugfs workspace create --name agent-b --new-branch feat/b --mode lightweight --task cargo --baseline main-v1
   ```
4. **后续依赖升级时**：在独立目录重新构建并发布新 Baseline（如 `main-v2`），再按保留策略清理旧基线：
   ```powershell
   yugfs baseline prune --keep 2 --dry-run
   yugfs baseline prune --keep 2
   ```
5. **与 T3 Code 等外部 Worktree 工具集成**：若外部工具已自动创建同卷 Git Worktree，可在其 `runOnWorktreeCreate` 初始化脚本中配置：
   ```powershell
   yugfs baseline apply --mode auto --match compatible --if-missing skip
   ```
   系统会自动优先复用同提交基线（或锁文件未变的最近兼容基线），走 ReFS 块克隆秒级水合缓存；若项目尚无可用基线则温和跳过不阻断启动。

> 若只想临时从当前干净、已停写的工作树直接继承缓存（不建 Baseline），可使用：
> ```powershell
> yugfs workspace create --mode lightweight --task cargo --source . --source-stable --dry-run --json
> ```
> **注意**：`--source-stable` 表示调用方承诺来源可信、整个读取期间无任何写入进程，且工具链与构建参数兼容。

### 第四步：查看、移除与异常恢复

```powershell
# 查看当前仓库（或 --all 全部仓库）的工作空间
yugfs workspace list
yugfs workspace info agent-a

# 安全移除（默认保护未提交修改；如需连同新建分支一并删除可加 --delete-branch）
yugfs workspace remove agent-a --dry-run
yugfs workspace remove agent-a

# 若创建或传输曾被 Ctrl+C 或崩溃中断，先预览再安全清理残留
yugfs workspace recover --dry-run
yugfs workspace recover
```

---

## 4. 使用注意事项

- **创建结果检查**：创建后请关注输出的 `nextActions`（`kind = command` 为建议命令，`manual` 为需人工确认事项）。
- **未提交修改**：默认不把主仓的未提交源码带入新工作空间；若主仓存在未提交修改，会在结果中给出明确提示。
- **独立目录克隆**：除了工作空间，`yugfs clone <源> <目标>` 也可作为通用的 ReFS 写时复制克隆工具独立使用，详见 [CLI 命令参考](cli-reference.md)。
- **高级配置与运维**：项目级任务配置见 [配置与 Rust Library 集成](configuration.md)，重启重挂与 VHDX 空间管理见 [日常运维手册](operations.md)。
