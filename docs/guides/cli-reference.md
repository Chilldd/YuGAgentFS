# CLI 命令与契约参考

`yugfs` 提供 **20 个命令/子命令**，覆盖环境诊断、受管卷管理（含开机自动挂载）、独立块克隆、工作空间生命周期与不可变 Baseline 管理（含外部 Worktree 注入）。

所有命令均支持 `--json`（可放在参数任意位置），所有写入或变更类命令均支持 `--dry-run` 只读预览。

---

## 1. 环境诊断与独立克隆

### `yugfs doctor`
检查本机运行环境或探测指定路径对的块克隆能力。

```powershell
# 综合环境诊断：当前卷能力、权限（管理员/普通用户）、线程上限、Git 版本、受管卷状态与空间告警
yugfs doctor
yugfs doctor --json

# 探测指定源与目标父目录的实际卷身份、同卷关系与块克隆支持情况
yugfs doctor <源路径> <目标路径> [--json]
```

### `yugfs clone`
独立复制或块克隆单个文件或目录树（目标本身必须尚不存在，父目录必须存在）。

```powershell
yugfs clone <源路径> <目标路径> [--mode clone|clone-only|copy|auto] [--threads N] [--dry-run] [--json]
```

| 参数 | 说明 |
|---|---|
| `--mode` | `clone`（默认，整簇克隆 + 小文件/尾部读写；有数据但零共享时拒绝）、`clone-only`（禁止任何文件数据读写）、`copy`（显式独立复制，可跨卷）、`auto`（预检确认能力限制时整批切换并报告原因） |
| `--threads N` | 覆盖默认复制线程上限（默认最多 8，且受逻辑处理器数和文件数限制） |
| `--dry-run` | 只读扫描并输出计划（克隆量、读写量、空洞量、阻断原因），不创建目标 |

---

## 2. 受管工作卷管理（`yugfs volume`）

> 登记目录默认为 `%LOCALAPPDATA%\YuG-Agents-FS`，可通过环境变量 `YUGFS_HOME` 指定独立目录。

| 命令 | 权限 | 用法与说明 |
|---|---|---|
| `volume create` | **需管理员** | `yugfs volume create <宿主目录> --size <容量> [--auto-mount] [--json]`<br>在孤立宿主目录下新建动态 VHDX、初始化 GPT、格式化 ReFS 并挂载至 `<宿主目录>\yugfs.volume`。容量单位 `GB` / `GiB` 均按 `2³⁰ B` 计算（例如 `--size 100GB` 或 `--size 52GiB`）。加 `--auto-mount` 可同步注册 Windows 开机自动挂载任务。 |
| `volume list` | 普通用户 | `yugfs volume list [--json]`<br>列出所有已登记受管卷（含未挂载与开机自动挂载状态）及本机已挂载的 ReFS 卷。 |
| `volume info` | 普通用户 | `yugfs volume info <volume-id> [--json]`<br>查看指定受管卷的镜像路径、挂载点、卷 GUID、块克隆能力、虚拟容量、卷内可用空间、宿主分配、宿主剩余空间与开机自动挂载状态。 |
| `volume mount` | **需管理员** | `yugfs volume mount <volume-id> [--home <登记目录>] [--json]`<br>重启后核验虚拟磁盘与卷身份并恢复目录挂载，绝不重新初始化或格式化。`--home` 用于在跨账户环境（如 `SYSTEM` 开机任务）显式指定受管卷登记目录。 |
| `volume automount` | `enable` / `disable` **需管理员**；`status` 普通用户可读 | `yugfs volume automount enable\|disable\|status <volume-id> [--json]`<br>通过 Windows Task Scheduler 2.0 COM 管理受管卷开机自动挂载任务（`\YuG-Agents-FS\Mount-<volume-id>`），以 `NT AUTHORITY\SYSTEM` 最高权限开机静默执行 `yugfs.exe volume mount <id> --home <登记目录>`。 |

---

## 3. 工作空间管理（`yugfs init` / `yugfs workspace`）

### `yugfs init`
显式初始化当前仓库所在 ReFS 卷的集中管理根（未手动调用时，首次 `workspace create` 会自动在卷入口下初始化 `.yug`）。

```powershell
yugfs init [--repo 路径] [--root 同卷目录] [--dry-run] [--json]
```

### `yugfs workspace create`
通过原生 Git Worktree 创建隔离工作空间，并按需继承受控构建缓存。

```powershell
yugfs workspace create `
  [--repo 路径] `
  [--from 版本] `
  [--branch 已有本地分支 | --new-branch 新分支名] `
  [--name 显示名称] `
  [--path 同卷目标路径] `
  [--mode standard|lightweight|cached-copy|auto] `
  [--task 任务ID]... `
  [--baseline 基线ID或名称 | --source 工作树路径 --source-stable] `
  [--trust-config] `
  [--allow-copy] `
  [--dry-run] `
  [--json]
```

关键参数说明：
- `--from`：默认 `HEAD`（detached HEAD），不带入主仓未提交修改。
- `--branch` / `--new-branch`：二选一；已有分支已被其他 Worktree 占用或目标分支已存在时拒绝。
- `--mode`：默认 `standard`（仅检出源码）。`lightweight` 要求同卷块克隆；`cached-copy` 显式普通复制；`auto` 能力不足时允许放弃可选缓存，加 `--allow-copy` 允许整批复制。
- `--task`：可重复指定多个任务 ID（先通过 `--dry-run --json` 查看自动发现的 `projects` 与任务 ID）。
- `--baseline` / `--source --source-stable`：二选一。推荐优先使用不可变 `--baseline`。
- `--trust-config`：显式授权读取目标提交中的 `.yug-workspace.toml`。

### `yugfs workspace list / info / remove / recover`

```powershell
# 查看工作空间列表（默认当前仓库，加 --all 查看当前管理根下全部仓库）
yugfs workspace list [--repo 路径] [--all] [--json]

# 查看单个工作空间详情（支持传 workspace-id 或名称）
yugfs workspace info <目标> [--repo 路径] [--all] [--json]

# 安全移除工作空间（默认拒绝删除含未提交修改的空间）
yugfs workspace remove <目标> [--repo 路径] [--all] [--force] [--delete-branch] [--dry-run] [--json]

# 清理中断或崩溃导致的残留工作空间与暂存目录（默认保护 Ready、持锁或脏工作空间）
yugfs workspace recover [目标] [--repo 路径] [--all] [--force] [--dry-run] [--json]
```

---

## 4. 不可变基线管理（`yugfs baseline`）

```powershell
# 从已验证且停写的来源发布不可变 Baseline
yugfs baseline create `
  [--repo 路径] [--from 版本] [--name 名称] `
  [--mode lightweight|cached-copy|auto] `
  [--task 任务ID]... `
  [--source 工作树路径] --source-stable `
  [--trust-config] [--allow-copy] [--dry-run] [--json]

# 列出基线 / 查看单个基线详情
yugfs baseline list [--repo 路径] [--all] [--json]
yugfs baseline info <目标> [--repo 路径] [--all] [--json]

# 安全删除指定基线（存在活跃读锁时自动拒绝）
yugfs baseline remove <目标> [--repo 路径] [--all] [--dry-run] [--json]

# 按保留数量淘汰旧基线
yugfs baseline prune [--repo 路径] [--all] [--keep N] [--dry-run] [--json]

# 清理残缺基线与暂存目录
yugfs baseline recover [目标] [--repo 路径] [--all] [--dry-run] [--json]

# 将受管 Baseline 缓存注入外部工具（如 T3 Code）已建好的同卷 Git Worktree
yugfs baseline apply [基线ID或名称] `
  [--worktree 路径] [--baseline 基线ID或名称] `
  [--mode lightweight|cached-copy|auto] `
  [--match exact|compatible] `
  [--if-missing error|skip] `
  [--task 任务ID]... `
  [--trust-config] [--allow-copy] [--dry-run] [--json]
```

`baseline apply` 关键选项说明：
- `--match`：默认 `exact`（严格同提交）；`compatible` 优先匹配同提交，未命中时对 `cargo`/`nsh` 等具备增量校验的任务按平台、锁文件与配置摘要严格匹配最近兼容基线。
- `--if-missing`：默认 `error`；`skip` 在正常无匹配基线时返回退出码 `0` 与 `outcome: "skipped"`，适合接入 T3 Code `runOnWorktreeCreate` 钩子而不阻断新对话启动（遇到记录损坏、路径越界或已有冲突目录仍返回非零退出码）。

---

## 5. 统一 JSON 输出契约与退出码

### 5.1 输出流分离原则
- 指定 `--json` 时，**`stdout` 仅输出单个最终 JSON 对象**，所有进度（`阶段 · N 个文件`）和诊断文本输出至 `stderr`。
- 单位统一：容量为**字节**，耗时为**毫秒**，时间戳为 **ISO 8601 UTC**。

### 5.2 顶层 JSON 结构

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

| 字段 | 说明 |
|---|---|
| `schemaVersion` | 固定为 `1` |
| `operationId` | 本次操作的唯一标识 |
| `command` | 命令名（如 `doctor`、`clone`、`volume create`、`workspace create`、`baseline prune`） |
| `success` / `status` | 成功：`true` / `"completed"`；失败：`false` / `"failed"`；取消：`false` / `"cancelled"` |
| `data` | 命令结构化结果；预检早期失败时可为 `null`。中断或执行失败时保留已采集的部分统计与 `cleanup` / `failure` 详情 |
| `warnings` | 告警数组（无告警时为 `[]`），包含获准回退原因、宿主空间告警、未带入修改提示等 |
| `error` | 成功为 `null`；失败或取消包含 `{ code, stage, message, path, osCode }` |

### 5.3 稳定退出码表

调用方应依据退出码与 `error.code` 分支处理，不要解析中文描述文本：

| 退出码 | 含义 | 典型 `error.code` |
|---:|---|---|
| `0` | 成功（包括成功的 `--dry-run` 预览） | 无 |
| `1` | 一般操作失败 | `SOURCE_NOT_FOUND`、`ACCESS_DENIED`、`FILE_IN_USE`、`SOURCE_CHANGED`、`DISK_FULL`、`CLONE_FAILED`、`VALIDATION_FAILED`、`CLEANUP_FAILED`、`BASELINE_NOT_FOUND`、`WORKSPACE_NOT_FOUND`、`VOLUME_ERROR`、`IO_ERROR`、`INTERNAL_ERROR` |
| `2` | 参数或用法错误 | `INVALID_ARGUMENT` |
| `3` | 目标路径或资源冲突 | `TARGET_EXISTS` |
| `4` | 存储能力或文件语义不支持 | `VOLUME_MISMATCH`、`CLONE_UNSUPPORTED`、`UNSUPPORTED_FILE` |
| `5` | 路径安全或归属边界拒绝 | `PATH_UNSAFE` |
| `130` | 用户取消且未发布（`Ctrl+C` / `Ctrl+Break`） | `CANCELLED` |
