# yugfs CLI 速查、JSON 契约与错误码分流处置

所有命令均支持 `--json`（可置于参数任意位置）；除 `volume create` / `volume mount` / `volume automount` 外的变更类命令均支持 `--dry-run`。

## 1. 核心子命令速查

### 环境诊断、帮助、版本、统计与独立块克隆
```powershell
yugfs --help [--json]
yugfs <命令> [子命令] --help [--json]
yugfs --version [--json]
yugfs doctor [--json]
yugfs doctor <源路径> <目标路径> [--json]
yugfs stats [--deep] [--repo 路径] [--all] [--json]
yugfs stats summary [--days N | --today] [--from 时间] [--to 时间] [--repo 路径] [--workspace ID] [--volume 卷ID] [--app-version 版本] [--operation 类型] [--group-by project|version] [--json]
yugfs stats dedup [--id 操作ID] [--repo 路径] [--workspace ID] [--volume 卷ID] [--days N | --today] [--from 时间] [--to 时间] [--operation 类型] [--app-version 版本] [--limit N] [--offset N] [--json]
yugfs stats history [--limit N] [--offset N] [--days N | --today] [--from 时间] [--to 时间] [--repo 路径] [--workspace ID] [--volume 卷ID] [--app-version 版本] [--operation 类型] [--json]
yugfs stats versions [--days N | --today] [--from 时间] [--to 时间] [--json]
yugfs stats compare <旧版本> <新版本> [--operation 类型] [--repo 路径] [--mode 模式] [--profile 构建模式] [--from-commit SHA] [--to-commit SHA] [--days N | --today] [--from 时间] [--to 时间] [--json]
yugfs stats capacity [--days N | --today] [--from 时间] [--to 时间] [--volume 卷ID] [--json]
yugfs stats sample [--repo 路径] [--all] [--deep] [--json]
yugfs stats export [--days N | --today] [--from 时间] [--to 时间] [--format jsonl|json]
yugfs stats status [--json]
yugfs stats prune --before <YYYY-MM-DD|UTC毫秒> (--dry-run | --yes) [--json]
yugfs clone <源路径> <目标路径> [--mode clone|clone-only|copy|auto] [--threads N] [--dry-run] [--json]
```

### 工作空间（`init` / `workspace`，默认 Lightweight 通用 COW）
```powershell
yugfs init [--repo 路径] [--root 同卷目录] [--dry-run] [--json]

# 默认 Lightweight COW
yugfs workspace create `
  [--repo 路径] [--name 名称] [--path 同卷路径] `
  [--ref 版本 | --from 版本 | --current | --snapshot 快照ID或名称] `
  [--branch 已有分支 | --new-branch 新分支] `
  [--inherit-ignored none|safe|paths] [--inherit 相对路径]... `
  [--allow-staged-flatten] [--allow-copy] `
  [--mode lightweight|standard] `
  [--dry-run] [--json]

# standard 仅检出 Git 版本，要求同卷，不支持 --current、--snapshot 或继承选项。
# 过渡兼容别名（与 workspace create 通用路径完全一致）
yugfs workspace derive ...

# 为外部工具（如 T3 Code）已建同卷 Git Worktree 安全应用非跟踪状态与结算收尾采样
yugfs workspace apply --worktree <路径> (--source <来源> | --snapshot <目标>) `
  [--inherit-ignored none|safe|paths] [--inherit 相对路径]... [--allow-copy] [--dry-run] [--json]
yugfs workspace settle [--worktree <路径>] [--deep] [--json]

# 统计、查询、安全移除、恢复、受限 Git 清理与协作式租约
yugfs workspace stats <目标> [--deep] [--repo 路径] [--all] [--json]
yugfs workspace list [--repo 路径] [--all] [--json]
yugfs workspace info <目标> [--repo 路径] [--all] [--json]
yugfs workspace remove <目标> [--repo 路径] [--all] [--force] [--delete-branch] [--dry-run] [--json]
yugfs workspace recover [目标] [--repo 路径] [--all] [--force] [--dry-run] [--json]
yugfs workspace prune-git [--repo 路径] (--dry-run | --yes) [--json]
yugfs workspace lease acquire <目标> --holder <持锁方> --purpose <用途> [--pid <PID>] [--repo 路径] [--all] [--json]
yugfs workspace lease release <目标> <租约ID> [--repo 路径] [--all] [--json]
yugfs workspace lease list <目标> [--repo 路径] [--all] [--json]
```

### 不可变工作空间快照（`snapshot`）
```powershell
yugfs snapshot create [--repo 路径] [--source 路径] --source-stable [--name 名称] `
  [--scope current|tracked-only] [--inherit-ignored none|safe|paths] [--inherit 相对路径]... `
  [--allow-copy] [--dry-run] [--json]
yugfs snapshot list [--repo 路径] [--all] [--json]
yugfs snapshot info <目标> [--repo 路径] [--all] [--verify] [--json]
yugfs snapshot restore <目标> [--name 名称] [--path 同卷路径] [--repo 路径] [--all] [--allow-copy] [--dry-run] [--json]
yugfs snapshot remove <目标> [--repo 路径] [--all] [--dry-run] [--json]
yugfs snapshot prune [--repo 路径] [--all] [--keep N] [--dry-run] [--json]
yugfs snapshot recover [目标] [--repo 路径] [--all] [--dry-run] [--json]
```

### 主动整文件去重（`dedup`）
```powershell
yugfs dedup [--mode whole-file] [--repo 路径] [--project 项目键 | --workspace 工作空间]... `
  [--dry-run | --execute --offline] `
  [--no-index | --rebuild-index] `
  [--threads N] [--timeout-ms N] [--read-budget-bytes N] [--memory-limit-bytes N] [--json]
```

### 受管工作卷（`volume`）
```powershell
yugfs volume list [--json]
yugfs volume info <volume-id> [--json]
yugfs volume compact-preflight <volume-id> [--home <登记目录>] [--json]                             # 纯只读预检
yugfs volume create <宿主目录> --size <N>GB|<N>GiB [--sparse | --no-sparse] [--auto-mount] [--json]  # 需管理员 & 授权；默认 --sparse
yugfs volume mount <volume-id> [--home <登记目录>] [--json]                                         # 需管理员 & 授权
yugfs volume recover [--dry-run] [--home <登记目录>] [<ID>] [--json]
yugfs volume automount enable|disable|status <volume-id> [--json]
```

---

## 2. 统一 JSON 输出结构与字段定位

```json
{
  "schemaVersion": 2,
  "operationId": "1a2b-18f43a2edfa0ccc4-1",
  "command": "workspace create",
  "success": true,
  "status": "completed",
  "data": {},
  "error": null,
  "warnings": []
}
```

| 场景 | 关键字段定位 |
|---|---|
| **通用 `workspace create` / `derive`（`DeriveReport`）** | `data.workspaceId`、`data.path`、`data.requestedMode`、`data.actualMode`、`data.cloneSupported`、`data.cloneVerified`、`data.clonedBytes`、`data.copiedBytes`、`data.isGitRepo`、`data.stats` |
| **普通工作树 `workspace create --mode standard`（`Workspace`）** | `data.workspaceId`、`data.path`、`data.requestedMode`、`data.actualMode`、`data.cloneSupported`、`data.cloneVerified`、`data.clonedBytes`、`data.copiedBytes` |
| **外部 Worktree `workspace apply` / `settle`** | `apply`: `data.worktree`、`data.sourceKind`、`data.cloneSupported`、`data.cloneVerified`、`data.clonedBytes`、`data.copiedBytes`、`data.stats`；`settle`: `data.persisted`、`data.persistenceStatus`（`persisted`/`partial`/`failed`/`disabled`）、`data.deep` |
| **`snapshot create/info/restore`** | `data.snapshotId`、`data.path`、`data.status`、`data.integrityVerified`、`data.storageStats`、`data.fileSemantics` |
| **`stats [--deep]` / `workspace stats --deep`** | 顶层模式契约字段与 `data.deep`：`logicalBytes`、`dedupedTotalPhysicalBytes`、`sharedWithPeersBytes`、`exclusivePhysicalClusterBytes`（仅范围内相对独占，非必然释放空间）、`measurementComplete`、`targetMeasurementComplete`、`peerMeasurementComplete`、`failedCount`、`peerFailedCount`、`excludedPeerCount`、`excludedItems`、`caveats` |
| **`help`（`-h` / `--help`）** | `data.topic`、`data.usage`（优先于业务分派，不触发任何写入或挂载） |
| **`dedup`（只读分析 / 离线执行）** | `data.mode`、`data.dryRun`、`data.execute`、`data.timings`、`data.summary`（`scannedFiles`、`consideredFiles`、`fingerprintHits`、`fullHashHits`、`hashReadBytes`、`logicalDuplicateBytes`、`alreadySharedBytes`、`plannedCloneBytes`、`estimatedReclaimableBytes`、`complete`）、`data.volumeEstimates`、`data.execution`（仅执行时：`clonedBytes`、`newlySharedBytes`、`verifiedFiles`、`verificationReadBytes`、`skipped`、`elapsedMs`） |
| **`stats summary` / `dedup` / `compare` / `sample` / `status`** | `summary`: `capacityScope`、`sharedVolumeIds`、`latestVolumeSample`、`latestDeepSample`；`dedup`: `totals`（`analyses`、`executions`、`cumulativeNewlySharedBytes`、`cowCreationClonedBytes`、`incomplete`）、`daily`、`latestByScope`、`comparisons`、`items`；`compare`: `comparability`（`comparable`/`partial`/`incomparable`/`insufficient`）、`before/after.workload`；`sample`: `persisted`、`persistenceStatus`；`status`: `persistedWriteFailures`、`diagnosticsPath`、`recentDiagnostics`、`currentBuild.sourceFingerprint` |
| **`volume list/info` / `volume compact-preflight`** | `volumeUsedBytes`、`imageLength`、`hostAllocatedBytes`、`imageSparse`、`canCompact`、`activeLeases`、`activeLocks`、`blockers`、`capacity` |
| **批量 `prune` / `recover`** | 即使退出 `0`，须检查 `data.items`、`data.skipped`、`data.failed`、`data.errors`（`workspace recover` 同时覆盖未完成工作空间与 `apply-intents` 残留） |

---

## 3. 退出码与错误码分流处置

| 退出码 | 错误码 | 触发场景与 Agent 推荐动作 |
|---:|---|---|
| `0` | 无 | 成功（含 `--dry-run`）。以实际返回的 `data.path` / `data.workspaceId` 为准 |
| `1` | `CONFLICTED_INDEX` | `--current`、`workspace apply` 或 `snapshot create` 检测到来源/目标存在未解决 Git 合并冲突；先解决冲突再执行 |
| `1` | `STAGED_CHANGES_UNSUPPORTED` | `--current` 检测到来源存在暂存区改动；提交/取消暂存，或经确认后显式加 `--allow-staged-flatten` |
| `1` | `SNAPSHOT_TAMPERED` | 不可变快照内容/清单校验失败；立即停止复用，排查外部写入后删除重建 |
| `1` | `SOURCE_CHANGED` / `SCANNED_FILE_CHANGED` | 采集/去重期间来源或候选文件元数据、映射或内容变化；确认完全停写后重试 |
| `1` | `TIMEOUT` / `READ_BUDGET_EXCEEDED` / `MEMORY_BUDGET_EXCEEDED` | 去重触发超时、读取预算或内存预算上限；检查 `data.partial`、`data.execution`（若已部分执行）与 `data.remainingScope`，按需调大预算或缩小范围重跑 |
| `1` | `CLONE_FAILED` | ReFS 块克隆调用失败或克隆后共享/内容复核未通过；检查 `error.osCode`、`data.execution` 与卷状态 |
| `1` | `FILE_IN_USE` / `WORKSPACE_IN_USE` / `WORKSPACE_LOCKED` | 目标被当前工作目录、构建锁、活跃租约或 Git 锁占用；先切出目录、等待进程结束或检查 `workspace lease list` |
| `1` | `DIRTY_WORKSPACE` / `UNSAVED_COMMITS` / `UNKNOWN_IGNORED_FILES` | `workspace remove` 保护未提交修改、未保存 detached HEAD 或未知忽略文件；先用 `workspace info --json` 核查，绝不盲目 `--force` |
| `1` | `AMBIGUOUS_TARGET` | 同名对象不唯一；改用精确 `workspaceId` / `snapshotId` |
| `1` | `DISK_FULL` | 运行 `doctor --json` 核对卷内 `freeBytes` 与宿主 `hostFreeBytes` |
| `1` | `ACCESS_DENIED` | 管理员卷命令须由用户授权在管理员终端执行；普通目录向用户报告 `error.path` |
| `2` | `INVALID_ARGUMENT` | 核对互斥参数（`--ref` / `--current` / `--snapshot`、`--branch` / `--new-branch`）与必选 `--source-stable` |
| `3` | `TARGET_EXISTS` | 目标已存在；更换 `--name`/`--path`，绝不覆盖 |
| `4` | `VOLUME_MISMATCH` / `CLONE_UNSUPPORTED` | 先核对来源与目标是否同卷。仅需同卷 Git 检出时可用 `--mode standard`，复制授权不能绕过同卷限制。 |
| `4` | `UNSUPPORTED_FILE` | 命中指向来源目录外的硬链接（如 pnpm 指向外部 `.pnpm-store`）、未知重解析点或 ADS；pnpm 场景直接使用默认 `--ref` 派生后运行原生 `pnpm install --offline` |
| `5` | `PATH_UNSAFE` | 命中敏感路径、路径穿越、目录嵌套或受管卷脱挂/身份替换；立即停止并报告 |
| `130` | `CANCELLED` | 操作取消；先运行 `workspace/snapshot recover --dry-run --json` 检查残留 |
