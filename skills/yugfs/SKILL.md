---
name: yugfs
description: >-
  在 Windows ReFS 卷上使用 yugfs CLI 管理轻量化 Git 工作空间（workspace）、不可变构建缓存基线（baseline）、
  同卷写时复制块克隆（clone）与受管工作卷诊断（doctor / volume）。
  当用户明确要求使用 yugfs、在 ReFS 卷上并发运行多个 Agent 工作空间、继承或发布构建缓存、
  排查 yugfs 创建/移除/恢复失败，或检查/管理受管 ReFS 卷时触发；普通单目录 Git 分支操作无需触发。
metadata:
  version: 0.3.0
  type: skill
---

# yugfs 工作空间引擎使用规范

使用本机 `yugfs` CLI 管理 Windows ReFS 轻量化 Git 工作空间、不可变缓存 Baseline 与块克隆。

## 核心原则

1. **机器调用一律加 `--json`**：解析 `stdout` 的单个 JSON 对象（`schemaVersion: 1`），依据退出码、`success`、`error.code`、`data` 与 `warnings` 决策，不解析中文文本；进度和诊断在 `stderr`。
2. **支持预览的变更操作先 `--dry-run`**：执行 `init`、`clone`、`workspace create/remove/recover`、`baseline create/apply/remove/prune/recover` 前先带 `--dry-run --json` 预览；正式执行时以实际返回值（如 `data.path`、`data.workspaceId`）为准，**严禁复用预览生成的路径或 ID**。
3. **默认 `standard`，按技术栈按需继承缓存**：避免盲目克隆本地产物，先确认项目技术栈、锁文件准入条件与本机工具链。
4. **绝不越权或暴力清理**：不擅自执行管理员建卷/重挂；不手工 `rm -rf` 或 `git worktree prune` 清理残缺空间；不未经审阅与确认滥用 `--force`、`--source-stable` 或 `--trust-config`。

---

## 标准执行流程

### 第一步：环境与卷能力诊断

执行工作空间或基线操作前，先在目标仓库目录运行：

```powershell
yugfs doctor --json
```

核对 `data.currentVolume`：可用条件为 `fileSystem == "ReFS"` **且** `blockRefcounting == true`。
- **当前主仓不在可用 ReFS 卷（如在 NTFS）**：
  - Workspace 与 Baseline 强制要求**主仓、基线与所有 Worktree 位于同一可用 ReFS 卷**；NTFS 主仓**不能**通过 `--path` 直接把工作空间建到另一个 ReFS 卷。
  - 若 `managedVolumes` 有 `mounted == false` 的卷，提示用户用管理员终端执行 `yugfs volume mount <volume-id>`（或执行 `yugfs volume automount enable <volume-id>` 开启开机自动挂载）。
  - 提示用户切换到 ReFS 卷上已有的主仓，或请其决定是否授权迁移/重新检出，或者在仅需源码隔离时改用普通 `git worktree`。
- 关注 `warnings`：若提示宿主剩余空间不足、VHDX 分配膨胀或自动挂载可执行路径失效，向用户转达并参考 [config-and-ops.md](references/config-and-ops.md)。

### 第二步：按技术栈选择模式

| 场景 | 推荐模式与做法 | 准入条件与说明 |
|---|---|---|
| **纯 Rust + 本机 `cargo` 为 `huacnlee/cargo`** | `workspace create`（默认 **`standard`**） | 本机已验证外部工具链经验：其中间产物默认复用 `$CARGO_HOME/targets/`，通常无需建 Baseline（具体行为以外部工具链实际配置为准） |
| **官方 Cargo / NSH / `--target-dir` Rust 项目** | 优先复用已有 Baseline；若新建，停写后 `baseline create --mode lightweight` → `workspace create --mode lightweight --task <ID> --baseline <id>` | Cargo 继承要求受控 `Cargo.lock`；NSH 要求受控 `scripts/nsh.mjs`。受控 Cargo/NSH `target` 内的闭环多硬链接会自动 CoW 拆分 |
| **.NET（`.csproj` / `.sln` / `.slnx`）** | **`standard`** + 目标内原生 `dotnet restore` / `dotnet build` | 避免 `bin/`、`obj/` 绝对路径残留，保留 NuGet 全局缓存 |
| **Node / npm** | 默认 `standard`；大型项目可选 `lightweight` / Baseline 继承 `node_modules` | 要求受控 `package-lock.json`；默认排除 `.vite`、`.cache`，继承后核实 `nextActions` |
| **pnpm Workspace** | 默认 **`standard`** + 原生 `pnpm install`；仅受信配置显式声明 `inherit = ["node_modules"]` 时启用继承 | 要求符合锁文件准入条件，支持受控子包路径；启用后重建内部及跨子包目录 Junction 并修正 `.modules.yaml` / `.pnpm-workspace-state-v1.json` 路径 |
| **Maven / Gradle / Python / CMake / Go** | **`standard`** | 自动发现项目并输出建议 `nextActions`，默认不继承缓存 |

> 可用 `yugfs workspace create --dry-run --json` 查看当前提交自动识别出的 `data.projects` 与候选任务 ID。

### 第三步：创建工作空间（或发布 Baseline）

1. **查看已有状态**：先执行 `yugfs workspace list --json` 和 `yugfs baseline list --json`。同名对象允许共存，但按名称操作可能触发 `AMBIGUOUS_TARGET`，后续**一律优先使用 `workspaceId` / `baselineId`**。
2. **预览并创建**：
   - 未指定 `--branch` / `--new-branch` 时默认 detached HEAD；同时传 `--branch` 与 `--from` 时两者必须指向同一提交。
   - **必须明确 `--mode` 才能继承缓存**：默认 `standard` 配合 `--baseline` 会报错，配合 `--source --source-stable` 会静默走纯源码创建而不继承缓存。参数组合细则见 [cli-and-errors.md](references/cli-and-errors.md)。
   ```powershell
   # 源码隔离
   yugfs workspace create --name <名称> --from <提交或分支> --new-branch <新分支> --dry-run --json
   yugfs workspace create --name <名称> --from <提交或分支> --new-branch <新分支> --json

   # 从不可变 Baseline 继承缓存（yugfs 自建工作空间）
   yugfs workspace create --name <名称> --new-branch <新分支> --mode lightweight --task <ID> --baseline <baseline-id> --dry-run --json
   yugfs workspace create --name <名称> --new-branch <新分支> --mode lightweight --task <ID> --baseline <baseline-id> --json

   # 为外部工具（如 T3 Code）已建好的同卷 Git Worktree 注入缓存
   yugfs baseline apply --mode auto --match compatible --if-missing skip --dry-run --json
   yugfs baseline apply --mode auto --match compatible --if-missing skip --json
   ```
3. **核对结果并切换工作目录**：
   - 核对实际返回的 `data.workspaceId`、`data.path`、`data.actualMode`、`data.cacheComplete` 与 `data.transfers`。
   - **后续所有编辑、构建与测试必须显式在 `data.path` 下执行**，切勿继续在原主仓修改。
   - 检查 `data.nextActions`：`kind == "command"` 须在 `data.path` 与 `nextActions[].directory` 拼合的目录中执行；`kind == "manual"` 向用户说明或人工核实。

### 第四步：移除、淘汰与异常恢复

- **移除工作空间前先保护成果并退出目录**：
  1. 先用 `yugfs workspace info <workspace-id> --json` 检查 `actualHead` 与 `actualBranch`，确认 detached HEAD 上的新提交已由分支或其他引用保留（建分支/提交/删分支须遵循用户授权）。
  2. **先切回主仓或父目录并关闭目标目录内占用进程**（当前目录在目标空间内会返回 `FILE_IN_USE`）。
  3. 先 `--dry-run --json` 再移除；默认不加 `--force`。若带 `--delete-branch` 并在空间移除后删分支失败，核对部分成功结果，避免重复移除。
  ```powershell
  yugfs workspace remove <workspace-id> --dry-run --json
  yugfs workspace remove <workspace-id> --json
  ```
- **批量清理与异常恢复**：
  ```powershell
  yugfs baseline prune --keep 2 --dry-run --json
  yugfs workspace recover --dry-run --json
  yugfs baseline recover --dry-run --json
  ```
  - 批量命令退出 `0` 不代表每项都成功清理：必须检查 `items`、`skipped`、`failed` 与 `errors`（`prune` 会跳过持锁基线；`recover` 遇到损坏记录会暂停孤立临时清理）。
  - 使用 `--all` 会覆盖当前管理根下**全部仓库**，执行前须确认影响范围。
  - 独立 `yugfs clone` 没有 `recover` 子命令，不可直接套用 Workspace / Baseline 恢复流程。

---

## 安全与授权红线

- **管理员命令须获用户授权**：`volume create`（至少 50 GiB、NTFS 宿主可用 ≥ 1 GiB，可选 `--auto-mount`，不支持 `--dry-run`）、`volume mount` 与 `volume automount enable/disable` 涉及磁盘/镜像或计划任务变更，不擅自调用。
- **`--trust-config` 必须审阅目标提交版本**：引擎读取的是**目标提交的 Git Blob**（未提交的本地磁盘配置不生效）。传 `--trust-config` 前先解析目标提交，运行 `git show <commit>:.yug-workspace.toml` 确认内容可信。
- **`--source-stable` 须确保停写且提交一致**：来源必须是本仓干净、与目标同提交的工作树根，且无并发构建写入。
- **不在 Baseline 目录内构建**：`.yug/baselines/` 为不可变只读源，禁止原地修改或运行构建。
- **保持 `YUGFS_HOME` 一致**：若设置了自定义 `YUGFS_HOME`，所有查询、移除与恢复命令必须沿用同一值。

---

## 按需查阅的参考文档

- **20 个子命令参数、缓存参数组合约束、成功/失败 JSON 定位与错误码分流处置**：阅读 [cli-and-errors.md](references/cli-and-errors.md)
- **`.yug-workspace.toml` 完整字段、配置生效边界、命令白名单与受管卷运维/VHDX 压缩**：阅读 [config-and-ops.md](references/config-and-ops.md)
