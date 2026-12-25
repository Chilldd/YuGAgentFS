# CLI 命令与契约参考

`yugfs` 提供 **23 个命令/子命令**，覆盖环境诊断与独立块克隆（2）、受管工作卷生命周期与恢复（6）、工作空间生命周期/租约/受限 Git 清理（8）以及不可变 Baseline 管理与外部注入（7）。

所有命令均支持 `--json`（可放在参数任意位置），所有写入、清理或恢复类命令均支持 `--dry-run` 只读预览。

---

## 1. 环境诊断与独立克隆（2 个）

### `yugfs doctor`
检查本机运行环境或探测指定路径对的块克隆能力。

```powershell
# 综合环境诊断：当前卷能力与容量评估、权限、线程上限、Git 版本、受管卷挂载/容量/膨胀状态及未清理建卷日志提醒
yugfs doctor
yugfs doctor --json

# 探测指定源与目标父目录的实际卷身份、同卷关系与块克隆支持情况
yugfs doctor <源路径> <目标路径> [--json]
```

综合模式（无位置参数）返回 `DoctorSummary`，其中新增以下容量评估结构：
- `currentCapacity`：当前目录所在卷的 `CapacityReport`（可为 `null`）；若当前目录位于受管动态 VHDX 卷内，会同时评估 ReFS 卷内空间与底层宿主 NTFS 剩余空间。
- `managedVolumes[].capacity`：每个已登记受管卷对应的 `CapacityReport`，包含：
  - `volumeFreeBytes` / `volumeUsedBytes` / `hostFreeBytes` / `virtualBytes` / `imageLength` / `hostAllocatedBytes`
  - `reclaimableEstimateBytes`（估算可回收宿主空间字节数）、`bloatRatio`（宿主分配与卷内占用比值）、`vhdxBloated`（是否达到显著膨胀阈值）
  - `risk`（`"ok" | "warning" | "blocked"`）、`blocked`（是否触发硬阻断）
  - `issues`（结构化问题数组 `{ severity, code, message, suggestion }`，如 `VOLUME_SPACE_LOW`、`VOLUME_SPACE_INSUFFICIENT`、`HOST_SPACE_LOW`、`HOST_SPACE_INSUFFICIENT`、`HOST_SPACE_UNKNOWN`、`VHDX_BLOAT`）
  - `warnings` / `suggestions`
- 当登记目录 `<YUGFS_HOME>/journals/` 下存在未清理的建卷操作日志时，`warnings` 会主动提示运行 `yugfs volume recover --dry-run`。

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

## 2. 受管工作卷管理（`yugfs volume`，6 个）

> 登记目录默认为 `%LOCALAPPDATA%\YuG-Agents-FS`，可通过环境变量 `YUGFS_HOME` 指定独立目录。

| 命令 | 权限 | 用法与说明 |
|---|---|---|
| `volume create` | **需管理员** | `yugfs volume create <宿主目录> --size <容量> [--auto-mount] [--json]`<br>在孤立宿主目录下执行宿主 NTFS 容量预检、获取宿主互斥锁并持久化建卷操作日志，依次新建动态 VHDX、初始化 GPT、格式化 ReFS、挂载至 `<宿主目录>\yugfs.volume`、实时核验并原子写入正式登记。容量单位 `GB` / `GiB` 均按 `2³⁰ B` 计算（例如 `--size 100GB` 或 `--size 52GiB`）。加 `--auto-mount` 可同步注册 Windows 开机自动挂载任务。 |
| `volume list` | 普通用户 | `yugfs volume list [--json]`<br>列出所有已登记受管卷（含未挂载与开机自动挂载状态）及本机已挂载的 ReFS 卷。 |
| `volume info` | 普通用户 | `yugfs volume info <volume-id> [--json]`<br>查看指定受管卷的镜像路径、挂载点、卷 GUID、块克隆能力、虚拟容量、卷内可用空间、宿主分配、宿主剩余空间与开机自动挂载状态。 |
| `volume mount` | **需管理员** | `yugfs volume mount <volume-id> [--home <登记目录>] [--json]`<br>重启后核验虚拟磁盘（`VirtualDiskId`）、磁盘区段与卷 GUID 并恢复目录挂载，绝不重新初始化或格式化。`--home` 用于在跨账户环境（如 `SYSTEM` 开机任务）显式指定受管卷登记目录。 |
| `volume recover` | 普通用户只读预览受限；**完整虚拟磁盘核验与恢复需管理员** | `yugfs volume recover [--dry-run] [--home <登记目录>] [<volume-id\|operation-id\|volume-guid>] [--json]`<br>扫描正式登记记录、`<YUGFS_HOME>/journals/` 下未清理建卷操作日志及无日志受管布局挂载卷，实时交叉核验对象身份（宿主目录、镜像、入口、`VirtualDiskId`、`BusType == 15`、GPT、卷 GUID、磁盘区段与 ReFS 块克隆能力）。<br>仅在两类严格安全场景下自动恢复：创建 VHDX 前中断清理过期日志（`incomplete-before-vhdx`），或已挂载未登记卷全部身份核验一致时补写正式登记记录并清理日志（`mounted-unregistered`）。其余异常一律返回 `action: "manual_required"` 并附带处置建议，**绝不自动删除 VHDX、重新格式化、重新分区、强制卸载或覆盖损坏记录**。 |
| `volume automount` | `enable` / `disable` **需管理员**；`status` 普通用户可读 | `yugfs volume automount enable\|disable\|status <volume-id> [--json]`<br>通过 Windows Task Scheduler 2.0 COM 管理受管卷开机自动挂载任务（`\YuG-Agents-FS\Mount-<volume-id>`），以 `NT AUTHORITY\SYSTEM` 最高权限开机静默执行 `yugfs.exe volume mount <id> --home <登记目录>`。 |

`volume recover` 返回的 `VolumeRecoverReport` 关键字段：
- `dryRun`、`scanned`、`recovered`、`manualRequired`、`skipped`、`failed`
- `items[]`：每项包含 `volumeId`、`operationId`、`hostRoot`、`vhdxPath`、`mountPath`、`volumeGuid`、`kind`（11 种枚举：`healthy`、`in-progress`、`incomplete-before-vhdx`、`unregistered-vhdx`、`attached-unmounted-disk`、`mounted-unregistered`、`unregistered-volume`、`unregistered-with-user-data`、`corrupted-record`、`corrupted-journal`、`identity-mismatch`）、`action`（`skipped` / `manual_required` / `would_recover` / `recovered` / `failed`）、`stage`（`VolumeStage`）、`reason`、`suggestion`、`recordWritten`、`journalRemoved`、`error`。

---

## 3. 工作空间管理（`yugfs init` / `yugfs workspace`，8 个）

### `yugfs init`
显式初始化当前仓库所在 ReFS 卷的集中管理根（未手动调用时，首次 `workspace create` 会自动在卷入口下初始化 `.yug`）。

```powershell
yugfs init [--repo 路径] [--root 同卷目录] [--dry-run] [--json]
```

### `yugfs workspace create`
通过原生 Git Worktree 创建隔离工作空间，并按需继承受控构建缓存（创建前自动执行卷内与宿主 NTFS 双侧容量预检）。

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
- `--baseline` / `--source --source-stable`：二选一。推荐优先使用不可变 `--baseline`（读取前自动复核 Baseline 内容完整性）。
- `--trust-config`：显式授权读取目标提交中的 `.yug-workspace.toml`。

### `yugfs workspace list` / `yugfs workspace info`

```powershell
# 查看工作空间列表（默认当前仓库，加 --all 查看当前管理根下全部仓库）
yugfs workspace list [--repo 路径] [--all] [--json]

# 查看单个工作空间详情（支持传 workspace-id 或名称）
yugfs workspace info <目标> [--repo 路径] [--all] [--json]
```

`workspace info`（以及 `workspace list` 中的 `workspaces[]`）包含完整状态与删除保护核查字段：
- **状态与占用**：
  - `status`：`ready` / `in-progress` / `incomplete` / `missing` / `unregistered` / `identity-mismatch`
  - `usageState`：`creating` / `removing` / `building` / `leased` / `idle` / `unknown`（仅基于本工具锁、Workspace Lease 与构建锁探测，无法拦截任意未接入外部进程）
  - `active`（布尔）、`activeLeases`（活跃 `LeaseInfo[]`）、`activeBuildDetected`（是否检测到活跃构建锁）
- **文件变更与缓存保护**：
  - `dirty`（是否有未提交修改）、`trackedModifiedCount`（已跟踪变更数）、`untrackedCount`（未跟踪文件数）
  - `unknownIgnoredCount`（未登记为受管缓存的忽略文件数）、`unknownIgnoredSample`（最多抽样路径列表）
  - `managedCachePaths`（创建或注入登记的受管缓存相对路径列表）
- **Git 提交保存与分支状态**：
  - `detachedHead`、`detachedCommitSaved`、`headPreservation`（`on-branch` / `saved-by-ref` / `unsaved-detached` / `unknown`）
  - `actualHead`、`actualBranch`、`gitRegistered`、`gitLocked`、`gitPrunable`

### `yugfs workspace remove` / `yugfs workspace recover`

```powershell
# 安全移除工作空间
yugfs workspace remove <目标> [--repo 路径] [--all] [--force] [--delete-branch] [--dry-run] [--json]

# 清理中断或崩溃导致的残留工作空间与暂存目录（默认保护 Ready、持锁或脏工作空间）
yugfs workspace recover [目标] [--repo 路径] [--all] [--force] [--dry-run] [--json]
```

`workspace remove` 非 `--force` 模式下自动执行的保护校验：
1. 活跃租约拦截（`WORKSPACE_IN_USE`）与当前工作目录位于目标空间内拦截（`FILE_IN_USE`）；
2. 活跃构建锁拦截（检测 `target` 及所有已登记受管缓存目录内的 `.cargo-lock` 等）；
3. Git Worktree 锁定（`WORKSPACE_LOCKED`）、未登记或 `.git` 损坏（`WORKSPACE_UNREGISTERED`）拦截；
4. 已跟踪修改与未跟踪文件拦截（`DIRTY_WORKSPACE`）；
5. 未登记为受管缓存的忽略文件（如 `.env`、私钥、本地数据）及受管缓存内敏感文件拦截（`UNKNOWN_IGNORED_FILES`），以及受管缓存对象身份变更拦截（`PATH_UNSAFE`）；
6. 未被任何分支、标签或远程引用保存的 detached HEAD 提交拦截（`UNSAVED_COMMITS`）。

`workspace remove` 与 `workspace recover` 仅定向清理目标工作空间，**绝不静默执行仓库级 `git worktree prune`**。

### `yugfs workspace prune-git`
受限的仓库级 Git Worktree 清理命令，用于显式清理失效的 Git Worktree 登记记录。

```powershell
# 第一步：只读预览受影响的 Worktree（标明是否为 YuGFS 受管记录）
yugfs workspace prune-git [--repo 路径] --dry-run [--json]

# 第二步：人工核对不会误伤外部或离线 Worktree 后显式执行
yugfs workspace prune-git [--repo 路径] --yes [--json]
```

- **强制二选一**：必须显式传入 `--dry-run` 或 `--yes`，缺省直接报 `INVALID_ARGUMENT`。
- 返回 `PruneGitReport`：包含 `repo`、`dryRun`、`pruned`、`candidates[]`（每项含 `path`、`locked`、`lockReason`、`pruneReason`、`managedByYugfs`）、`gitOutput` 与 `warnings`（若存在 `managedByYugfs: false` 的外部 Worktree 会发出明确警告）。

### `yugfs workspace lease`
管理工作空间的协作式外部租约，供上层编排器、Agent 会话或外部脚本在占用工作空间期间防止被误删或误回收。

```powershell
# 申请外部租约（--pid 可选，默认记录调用进程 PID；通过 PID 存活性与锁文件跟踪活跃状态）
yugfs workspace lease acquire <目标> --holder <持锁方> --purpose <用途> [--pid <PID>] [--repo 路径] [--all] [--json]

# 释放指定租约
yugfs workspace lease release <目标> <租约ID> [--repo 路径] [--all] [--json]

# 列出指定工作空间当前登记的所有租约及其活跃状态
yugfs workspace lease list <目标> [--repo 路径] [--all] [--json]
```

关键说明：
- `acquire` 返回 `LeaseInfo`（`leaseId`、`workspaceId`、`holder`、`purpose`、`pid`、`acquiredAtMs`、`active`、`lockBacked`）；
- `release` 返回 `LeaseReleaseResult`（`workspaceId`、`leaseId`、`released`）；
- `list` 返回 `LeaseList`（`workspaceId`、`leases[]`）；
- CLI 创建的外部租约基于目标 PID 存活探测判定活跃性（Rust 库内置的 `WorkspaceLease` RAII 句柄同时持有 OS 文件锁 `lockBacked: true`）；若持有进程异常退出，后续查询与清理会自动识别过期租约。

---

## 4. 不可变基线管理（`yugfs baseline`，7 个）

```powershell
# 从已验证且停写的来源发布不可变 Baseline（含双侧容量预检、流式 SHA-256 摘要与文件只读属性保护）
yugfs baseline create `
  [--repo 路径] [--from 版本] [--name 名称] `
  [--mode lightweight|cached-copy|auto] `
  [--task 任务ID]... `
  [--source 工作树路径] --source-stable `
  [--trust-config] [--allow-copy] [--dry-run] [--json]

# 列出基线
yugfs baseline list [--repo 路径] [--all] [--json]

# 查看单个基线详情（加 --verify 触发流式 SHA-256 树内容完整性深度校验）
yugfs baseline info <目标> [--repo 路径] [--all] [--verify] [--json]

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

### `baseline info --verify` 与内容完整性说明
- 不带 `--verify` 时：`baseline info` 返回元数据与目录身份检查结果（`directoryExists`、`identityMatched`、`entriesIntact`、`readonlyProtected`、`immutabilityMode`、`sourceStabilityNote`、`buildFacts`）。
- 带 `--verify` 时：在共享读锁下对每个缓存条目递归计算流式 SHA-256 内容摘要与文件数量，并比对发布时记录的 `entries[].contentDigest` 与 `fileCount`：
  - 校验通过：`integrityVerified: true`，并在 `integrity`（`BaselineIntegrityReport`）中返回各条目核验明细；
  - 旧版无摘要记录：兼容通过（`integrity.legacyDigestMissing: true`、`entries[].contentVerified: false`），并在 `warnings` 中明确提示仅完成了目录身份与元数据核验；
  - 检测到外部篡改（包括同大小同时间戳改动或新增非法链接）：返回错误码 `BASELINE_TAMPERED`（退出码 `1`），且在 `error` 与 `data`（`BaselineIntegrityReport`）中附带篡改明细。

### `baseline apply` 关键选项说明
- `--match`：默认 `exact`（严格同提交）；`compatible` 优先匹配同提交，未命中时对 `cargo`/`nsh` 等具备增量校验的技术栈按平台、锁文件与工作区构建配置摘要严格匹配最近兼容基线。
- `--if-missing`：默认 `error`；`skip` 在正常无匹配基线时返回退出码 `0` 与 `outcome: "skipped"`，适合接入外部 Worktree 钩子而不阻断流程（遇到记录损坏、路径越界、基线被篡改或已有冲突目录仍返回非零退出码）。

---

## 5. 正式 JSON Schema 契约、兼容性规则与退出码

### 5.1 正式 Schema 文件与版本演进规则
`yugfs --json` 的完整机器消费契约定义在仓库正式 Schema 文件中（JSON Schema Draft 2020-12）：
- Schema 定义：[schemas/yugfs-cli-v1.schema.json](../../schemas/yugfs-cli-v1.schema.json)
- 契约与兼容性说明：[schemas/README.md](../../schemas/README.md)
- 自动化契约回归测试：[crates/cli/tests/contract.rs](../../crates/cli/tests/contract.rs)

兼容性规则（`schemaVersion: 1`）：
1. **主版本不可破坏**：在 `v1` 生命周期内，不删除既有必填字段、不改变既有字段类型/语义、不改变既有枚举值含义、不改变既有退出码映射。
2. **向后兼容演进**：仅允许新增可选字段、新增子命令、新增错误码或新增可选枚举值；破坏性变更必须发布新主版本（如 `schemaVersion: 2`）。
3. **禁止解析中文文案**：上层调用方（脚本、编排器、Coding Agent）必须仅依赖 `schemaVersion`、`success`、`status`、`command`、`data` 结构化字段、`error.code`、`error.stage`、`error.osCode` 与进程退出码做分支判定，**严禁正则匹配或字符串解析中文 `message`、`warnings`、`reason`、`suggestion`**。

### 5.2 输出流分离原则
- 指定 `--json` 时，**`stdout` 仅输出单个最终 JSON 对象**，所有进度（`阶段 · N 个文件`）和诊断文本输出至 `stderr`。
- 单位统一：容量为**字节**，耗时为**毫秒**，时间戳为 **UNIX 毫秒或 ISO 8601 UTC**（按 Schema 定义）。

### 5.3 顶层 JSON 信封结构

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
| `schemaVersion` | 固定为整数 `1` |
| `operationId` | 本次操作的唯一追踪标识；当 `data` 内含 `operationId` 时与之保持一致 |
| `command` | 规范化子命令名（成功时必为 23 个已注册子命令之一） |
| `success` / `status` | 成功：`true` / `"completed"`；失败：`false` / `"failed"`；取消：`false` / `"cancelled"` |
| `data` | 成功时为对应子命令载荷；失败/取消时为 `null` 或携带部分成功/诊断上下文（如 `CapacityReport`、`BaselineIntegrityReport`、`WorkspaceCreateFailureData`、`VolumeOperationFailureData`、`CloneReport` 等，见 Schema `$defs.FailureData`） |
| `warnings` | 非阻断提示数组（无告警时为 `[]`） |
| `error` | 成功为 `null`；失败或取消包含 `{ code, stage, message, path, osCode }` |

### 5.4 稳定退出码与常见错误码表

| 退出码 | 顶层 `status` | 对应 / 典型 `error.code` | 含义 |
|---:|---|---|---|
| `0` | `completed` | `null` | 命令成功（含 `--dry-run`、只读查询与 `baseline apply --if-missing skip`） |
| `1` | `failed` | 见下表常见运行时错误码 | 一般操作失败、前置保护拒绝、环境/系统错误或部分失败 |
| `2` | `failed` | `INVALID_ARGUMENT` | 参数缺失、重复或用法错误（如 `workspace prune-git` 未传 `--dry-run`/`--yes`） |
| `3` | `failed` | `TARGET_EXISTS` | 目标路径、工作空间、基线或记录已存在 |
| `4` | `failed` | `VOLUME_MISMATCH`、`CLONE_UNSUPPORTED`、`UNSUPPORTED_FILE` | 跨卷、非 ReFS 块克隆卷或不支持的文件形态 |
| `5` | `failed` | `PATH_UNSAFE` | 路径越界、名称非法、重解析点/对象身份不匹配或安全边界拒绝 |
| `130` | `cancelled` | `CANCELLED` | 用户或调用方取消且未发布（`Ctrl+C` / `Ctrl+Break` / `CancelToken`） |

常见退出码 `1` 业务与系统错误码速查：

| `error.code` | 典型触发场景 |
|---|---|
| `UNSAVED_COMMITS` | `workspace remove` 检测到 detached HEAD 提交未被任何分支/标签/远程引用保存，或无法确认保存状态 |
| `UNKNOWN_IGNORED_FILES` | `workspace remove` / `recover` 检测到未登记为受管缓存的忽略文件（如 `.env`、私密配置）或受管缓存目录内存在敏感文件 |
| `DIRTY_WORKSPACE` | 工作空间存在未提交的已跟踪修改或未跟踪文件 |
| `WORKSPACE_IN_USE` | 工作空间存在活跃外部租约（Lease）或正在被其他进程创建/移除 |
| `WORKSPACE_LOCKED` / `WORKSPACE_UNREGISTERED` | Git Worktree 已锁定，或未在 Git 正常登记 / `.git` 元数据损坏 |
| `BASELINE_TAMPERED` | `baseline info --verify` 或读取/派生/注入 Baseline 时检测到内容 SHA-256 摘要、文件数或目录结构被外部篡改（`data` 附带 `BaselineIntegrityReport`） |
| `BASELINE_IN_USE` | Baseline 存在活跃读锁或正在被创建/清理 |
| `NO_MATCHING_BASELINE` / `EXPLICIT_BASELINE_REQUIRED` | `baseline apply` 未找到匹配基线，或存在多条候选需显式指定基线 |
| `DISK_FULL` | ReFS 卷内剩余空间或底层动态 VHDX 宿主 NTFS 剩余空间触发容量预检硬阻断，或写入遭遇 OS 磁盘满（预检拒绝时 `data` 附带 `CapacityReport`） |
| `FILE_IN_USE` | 当前工作目录位于目标工作空间内、存在活跃构建锁（如 `.cargo-lock`）或文件被外部进程占用 |
| `ACCESS_DENIED` | 权限不足（如非管理员调用 `volume create` / `volume mount` / `volume automount enable`） |
| `SOURCE_NOT_FOUND` / `WORKSPACE_NOT_FOUND` / `BASELINE_NOT_FOUND` | 源路径、目标工作空间或目标基线不存在 |
| `SOURCE_CHANGED` / `INCOMPATIBLE_CACHE` / `BRANCH_IN_USE` | 来源在采集前后变化、缓存 `BuildFacts` 不兼容、目标分支已被其他 Worktree 占用 |
| `CORRUPT_RECORD` / `VOLUME_NOT_READY` / `VOLUME_ERROR` | 登记记录损坏、受管卷未就绪或底层卷操作失败 |
| `PRUNE_PARTIAL_FAILURE` / `RECOVER_PARTIAL_FAILURE` | 批量裁剪或恢复中部分条目失败（`data` 保留完整分项报告） |
| `GIT_ERROR` / `CLONE_FAILED` / `IO_ERROR` / `INTERNAL_ERROR` | Git 子命令、块克隆或系统 I/O 异常 |
