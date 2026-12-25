# yugfs CLI 速查、JSON 契约与错误码分流处置

所有命令均支持 `--json`（可置于参数任意位置）；除 `volume create` / `volume mount` / `volume automount` 外的变更类命令均支持 `--dry-run`。

## 1. 全量 20 个子命令速查

### 环境诊断与独立块克隆

```powershell
yugfs doctor [--json]
yugfs doctor <源路径> <目标路径> [--json]
yugfs clone <源路径> <目标路径> [--mode clone|clone-only|copy|auto] [--threads N] [--dry-run] [--json]
```

- `clone` 要求目标路径尚不存在（包括空目录、文件或失效链接），父目录必须已存在。
- `clone` 模式：`clone`（默认，整簇克隆 + 小文件/尾部读写，零共享拒绝）、`clone-only`（禁止任何数据读写）、`copy`（显式复制，可跨卷）、`auto`（预检能力受限时整批切换并报原因）。

### 受管工作卷（`volume`）

```powershell
yugfs volume list [--json]                                                      # 普通用户可用
yugfs volume info <volume-id> [--json]                                          # 普通用户可用
yugfs volume create <宿主目录> --size <N>GB|<N>GiB [--auto-mount] [--json]       # 需管理员 & 授权；不支持 --dry-run
yugfs volume mount <volume-id> [--home <登记目录>] [--json]                      # 需管理员 & 授权；不支持 --dry-run
yugfs volume automount enable|disable <volume-id> [--json]                      # 需管理员 & 授权；不支持 --dry-run
yugfs volume automount status <volume-id> [--json]                              # 普通用户可用
```

> 容量单位 `GB` 与 `GiB` 均按 `2³⁰ B` 解释；`volume create` 要求至少 **50 GiB** 且按 512 B 扇区对齐，宿主目录须为可用空间至少 **1 GiB** 的 NTFS 目录。受管卷固定挂载至 `<宿主目录>\yugfs.volume`。

### 工作空间生命周期（`init` / `workspace`）

```powershell
yugfs init [--repo 路径] [--root 同卷目录] [--dry-run] [--json]

yugfs workspace create `
  [--repo 路径] [--from 版本] `
  [--branch 已有本地分支 | --new-branch 新分支名] `
  [--name 名称] [--path 同卷目标路径] `
  [--mode standard|lightweight|cached-copy|auto] `
  [--task 任务ID]... `
  [--baseline 基线ID或名称 | --source 工作树路径 --source-stable] `
  [--trust-config] [--allow-copy] [--dry-run] [--json]

yugfs workspace list [--repo 路径] [--all] [--json]
yugfs workspace info <workspace-id|名称> [--repo 路径] [--all] [--json]
yugfs workspace remove <workspace-id|名称> [--repo 路径] [--all] [--force] [--delete-branch] [--dry-run] [--json]
yugfs workspace recover [目标] [--repo 路径] [--all] [--force] [--dry-run] [--json]
```

### 不可变缓存基线（`baseline`）

```powershell
yugfs baseline create `
  [--repo 路径] [--from 版本] [--name 名称] `
  [--mode lightweight|cached-copy|auto] `
  [--task 任务ID]... `
  [--source 工作树路径] --source-stable `
  [--trust-config] [--allow-copy] [--dry-run] [--json]

yugfs baseline list [--repo 路径] [--all] [--json]
yugfs baseline info <baseline-id|名称> [--repo 路径] [--all] [--json]
yugfs baseline remove <baseline-id|名称> [--repo 路径] [--all] [--dry-run] [--json]
yugfs baseline prune [--repo 路径] [--all] [--keep N] [--dry-run] [--json]
yugfs baseline recover [目标] [--repo 路径] [--all] [--dry-run] [--json]

yugfs baseline apply [基线ID或名称] `
  [--worktree 路径] [--baseline 基线ID或名称] `
  [--mode lightweight|cached-copy|auto] `
  [--match exact|compatible] `
  [--if-missing error|skip] `
  [--task 任务ID]... `
  [--trust-config] [--allow-copy] [--dry-run] [--json]
```

---

## 2. 缓存继承参数组合约束（防踩坑）

| 组合 / 场景 | 实际引擎行为 |
|---|---|
| `workspace create` 默认 `standard` + `--baseline` | 拒绝，返回 `INVALID_ARGUMENT` |
| `workspace create` 默认 `standard` + `--source --source-stable` | **不执行缓存继承**，按纯源码模式成功创建；需继承时必须显式传 `--mode lightweight\|cached-copy\|auto` |
| `workspace create` 非 `standard` + `--source`（工作树直传） | 必须同时选择任务（`--task` 或受信默认任务）并传 `--source-stable` |
| `baseline create` | 默认 `--mode auto`；必须传 `--source-stable` 且提供任务（`--task` 或受信默认任务） |
| 显式传 `--task` | **替换** `.yug-workspace.toml` 中 `[workspace].tasks` 默认集合（不与配置合并） |
| `--branch` 与 `--from` 同传 | 两者必须解析到同一提交，否则拒绝 |
| `baseline apply` | 仅支持**外部已登记的干净 linked Git Worktree 根目录**（拒绝主工作树、子目录、未登记目录与脏工作树）；支持最多 1 跳目录 Junction 解析至受管 ReFS 卷。`--match` 默认 `exact`，`compatible` 优先同提交，未命中时仅对 `cargo`/`nsh` 严格核验平台 + 锁文件 + `.yug-workspace.toml` 摘要；`--if-missing skip` 仅在正常无匹配基线时返回退出码 `0`（`outcome: "skipped"`），不掩盖损坏记录或冲突目录 |

直传示例（仅确认来源干净、与目标同提交且已完全停写时使用）：
```powershell
yugfs workspace create --name a1 --mode lightweight --task cargo --source . --source-stable --dry-run --json
```

---

## 3. 统一 JSON 输出结构与各操作字段定位

```json
{
  "schemaVersion": 1,
  "operationId": "1a2b-18f43a2edfa0ccc4-1",
  "command": "workspace create",
  "success": true,
  "status": "completed",
  "data": {},
  "error": null,
  "warnings": []
}
```

- `status`：`completed`（成功）、`failed`（失败）、`cancelled`（取消）。
- 单位约定：容量为**字节**，耗时为**毫秒**；记录时间戳字段（如 `createdAtMs`、`updatedAtMs`）为 **Unix 毫秒时间戳**。

### 成功 / 失败 / 取消时的 `data` 定位表

| 场景 | 实际核对路径 |
|---|---|
| **Workspace 创建成功** | `data.workspaceId`、`data.path`、`data.actualMode`、`data.cacheComplete`、`data.transfers[]`、`data.nextActions[]` |
| **Workspace 创建失败 / 取消** | `data.workspace`（含 `directoryCreated`/`workspaceCreated`/`sourceReady`/`cacheComplete`）、`data.failure`（底层传输清理报告可能位于 `data.failure.cleanup`） |
| **Workspace 移除带 `--delete-branch` 部分失败** | `data.directoryRemoved`、`data.gitUnregistered`、`data.recordRemoved`、`data.branchDeleted`（空间已删仅删分支失败时不要重复 `remove`） |
| **Baseline 应用成功 / 跳过 / 幂等** | `data.outcome`（`planned`/`applied`/`skipped`/`alreadyApplied`）、`data.reason`、`data.matchedMode`（`exact`/`compatible`）、`data.worktree`、`data.baselineId`、`data.transfers[]`、`data.nextActions[]` |
| **Baseline 创建失败 / 取消** | `data.baseline`、`data.failure` |
| **独立 `clone` 失败 / 取消** | `data.published`、`data.cleanup`（独立 `clone` 无 `recover` 子命令） |
| **参数错误或早期前置失败** | `data` 可能为 `null`，以 `error.{code,stage,message,path,osCode}` 为准 |
| **批量 `prune` / `recover`** | 即使退出 `0`，也须检查 `data.items`、`data.skipped`、`data.failed`、`data.errors` |

---

## 4. 退出码与错误码分流处置指南

| 退出码 | 错误码 | 触发场景区分与 Agent 推荐动作 |
|---:|---|---|
| `0` | 无 | 成功（含 `--dry-run`）。核对 `actualMode`、`cacheComplete`、`warnings`、`nextActions`（批量操作再查 `skipped`/`failed`） |
| `1` | `ACCESS_DENIED` | `volume create/mount/automount enable\|disable` → 提示用户用管理员终端；普通目录 → 向用户报告 `error.path` 权限问题 |
| `1` | `SOURCE_CHANGED` | **按 `error.stage` 分流**：`plan` 阶段通常是来源非本仓工作树根、来源 `HEAD` 与目标提交不同、来源有未提交修改、或 Baseline 与目标提交不匹配（**等待无效**，须核对提交与 `git status`）；`validate`/`transfer` 阶段说明读取期源被改动，确认停写后再重试 |
| `1` | `FILE_IN_USE` | **按命令与 `error.stage` 分流**：`workspace remove` 的 `preflight` 阶段常为当前工作目录与目标空间重叠（**先切回主仓并关闭占用进程**，等待无效）；传输阶段为构建/文件锁占用，确认构建结束后有限重试或改用 Baseline/`standard` |
| `1` | `WORKSPACE_LOCKED` | 目标 Git worktree 已锁定；核实原因后先解锁，或在用户确认后使用 `--force` |
| `1` | `AMBIGUOUS_TARGET` | 存在多个同名工作空间或基线；先运行 `list --json` 获取精确 `workspaceId` / `baselineId` 再操作 |
| `1` | `DISK_FULL` | 运行 `yugfs doctor --json` 核对卷内 `freeBytes` 与宿主 `hostFreeBytes`，清理旧空间/基线或请用户扩容/压缩 |
| `1` | `BASELINE_NOT_FOUND` / `WORKSPACE_NOT_FOUND` | 运行 `baseline/workspace list --all --json` 核对 ID 与环境变量 `YUGFS_HOME` |
| `1` | `CLONE_FAILED` / `VALIDATION_FAILED` / `VOLUME_NOT_READY` | 保留 `data.failure` 与 `error` 现场；Workspace/Baseline 走 `recover --dry-run --json` 评估，切勿手工强删 |
| `2` | `INVALID_ARGUMENT` | 对照第 1–2 节核对参数拼写、互斥项（`--branch`/`--new-branch`、`--baseline`/`--source`）、模式与任务必选条件 |
| `3` | `TARGET_EXISTS` | 目标路径、目录、文件或镜像已存在；更换 `--name`/`--path` 或检查已有对象，绝不尝试覆盖 |
| `4` | `VOLUME_MISMATCH` / `CLONE_UNSUPPORTED` | 主仓与目标未在同一可用 ReFS 卷（`fileSystem == "ReFS"` 且 `blockRefcounting == true`）；主仓在 NTFS 时不可跨卷传 `--path`；独立 `clone` 可按需确认是否改用 `--mode copy` |
| `4` | `UNSUPPORTED_FILE` | 命中树外硬链接、未知重解析点、ADS、受保护 DACL 或完整性流；检查 `error.path`，排除无关目录或改用 `standard` |
| `5` | `PATH_UNSAFE` | 命中敏感路径（`.git`/`.env*`/密钥）、路径穿越、管理根嵌套、宿主非 NTFS/空间不足，或受管卷脱挂/入口替换；立即停止并报告 |
| `130` | `CANCELLED` | 用户或信号取消。**多项传输场景下前项可能已发布**，须核对 `data.workspace` / `data.baseline` / `data.transfers`；Workspace/Baseline 先用 `recover --dry-run --json` 确认残留，独立 `clone` 检查 `data.published` 与 `data.cleanup` |
