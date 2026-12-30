# CLI 命令与契约参考

`yugfs` 提供围绕 **通用轻量化工作空间（`workspace`）**、**不可变快照（`snapshot`）**、**真实存储统计（`stats`）**、**受管工作卷（`volume`）**、**环境诊断与独立块克隆（`doctor` / `clone`）** 以及 **历史 Baseline 兼容（`baseline`）** 收敛的完整 CLI。

所有命令均支持 `--json`（可置于参数任意位置）；除管理员磁盘操作（`volume create` / `volume mount` / `volume automount`）外，全部写入、清理与恢复类命令均支持 `--dry-run` 只读预览。

---

## 1. 环境诊断与独立块克隆

### `yugfs --version`
```powershell
yugfs --version [--json]
```
输出当前二进制的 `BuildIdentity`（含 `version`、`gitCommit`、`gitDirty`、`sourceFingerprint`、`buildProfile`、`targetTriple`、`buildId`、`statsSchemaVersion`）。

### `yugfs doctor`
```powershell
yugfs doctor [--json]
yugfs doctor <源路径> <目标路径> [--json]
```
输出当前卷能力与容量评估（`currentVolume`、`currentCapacity`）、权限、线程上限、Git 版本、所有受管卷状态（含 `imageSparse`、`isPhysicalDevDrive`、`bloatRatio`、`vhdxBloated`、`autoMount`）及未清理建卷日志提醒。

### `yugfs clone`
```powershell
yugfs clone <源路径> <目标路径> [--mode clone|clone-only|copy|auto] [--threads N] [--dry-run] [--json]
```
独立文件或目录树写时复制块克隆（目标必须尚不存在，父目录必须存在）。

### `yugfs dedup`
```powershell
yugfs dedup --project KEY [--repo 路径] [--dry-run] [--json]
yugfs dedup --workspace ID [--workspace ID ...] [--repo 路径] [--dry-run] [--json]
yugfs dedup [--repo 路径] [--dry-run] [--json]   # 仅当当前目录位于唯一受管工作空间内时
# 先停止所有来源和目标工作空间中的构建、编辑和其他写入，再显式执行
yugfs dedup --workspace ID1 --workspace ID2 --execute --offline --json
yugfs dedup --project KEY --mode whole-file --execute --offline
```
- 默认分析，`--dry-run` 可省略。执行必须显式指定范围并同时传入 `--execute --offline`，不能再带 `--dry-run`。未开放混合模式。
- `--offline` 表示调用方保证所有选定工作空间全程停写。YuGFS 不会暂停外部程序，未停写时抢占句柄可能使构建失败。仅开放 4 KiB 簇、支持块克隆的 ReFS 卷。遇到工作空间锁、活跃租约或检测到的构建锁会拒绝执行。
- 每次重新扫描，使用受保护句柄逐字节比较完整文件，原地共享未共享的完整簇，保留尾部。文件占用、属性不兼容、身份或映射变化时跳过，见 `execution.skipped`。分析阶段排除项见顶层 `skipped`。
- `summary` 为执行前估算。`execution.clonedBytes` 统计成功提交量，`newlySharedBytes` 只计复核通过的新增共享量，均不代表已释放空间。`ranges` 记录每段偏移、长度、复核状态和映射段数量变化。
- 取消或中途失败时保留成功区间，检查错误返回的 `data.execution`。再次确认停写后重跑同一命令，已共享区间不会重复处理。若进程直接退出，重新分析确认当前状态。内容或元数据复核失败应先排查原因。
- 只接受 `--project KEY` 或可重复的 `--workspace ID`（`workspaceId`、绝对路径、目录名或名称，须在当前卷受管记录中唯一匹配）；不接受任意位置路径，不跟随重解析点，不扩大同卷发现。
- 裸命令和只带 `--dry-run` 仅在当前目录唯一对应受管工作空间时分析该空间，否则明确拒绝并提示指定 `--project` 或 `--workspace`；不隐式扫描整卷或整个项目的多个工作空间。
- 只接受 `--project KEY`（仅匹配该项目登记的工作空间）或可重复的 `--workspace ID`（`workspaceId`、绝对路径、目录名或名称，须在当前卷受管记录中唯一匹配）；不接受任意位置路径，不跟随重解析点，不扩大同卷发现。扫描前还会校验管理根登记身份、工作空间目录身份、记录状态和来源（Git worktree 登记或普通目录派生记录），失效或被替换的记录只报告跳过，不参与扫描。
- 统计口径：`summary.logicalDuplicateBytes`（同内容组扣除一份代表后的重复逻辑长度）、`summary.alreadySharedBytes`（分析时已共享的重复逻辑区间）、`summary.plannedCloneBytes`（拟克隆完整簇区间）、`summary.estimatedReclaimableBytes`（按卷模拟物理并集前后差，不重复计算组外引用；仅范围内估算，不代表磁盘实际立即回收）。`skipped`、`hardlinks`、`files` 保留逐项原因与映射覆盖（`coverage`、`mappings`、`tailBytes`、`unknownBytes`）。
- 结果按卷独立：跨卷工作空间或非 ReFS 块克隆卷在工作空间范围中跳过并报告，不跨卷比较或估算。
- 即使只分析，也会在 `YUGFS_HOME/dedup` 按工作空间更新 SQLite 索引，保存路径、文件身份、元数据和摘要。可用 `--no-index` 禁用，或用 `--rebuild-index` 隔离所选根的旧库并重新扫描（旧库保留为 `.bak`）。索引锁冲突或损坏时告警并退回无缓存扫描。单次操作统计沿用 `stats` 持久化（`persistenceStatus`、`persisted`、`operationStats`），`YUGFS_STATS=off` 时不写统计库。
- 例如 `yugfs dedup --project KEY --threads 2 --timeout-ms 60000 --read-budget-bytes 1073741824 --memory-limit-bytes 268435456 --json`。哈希默认单线程，可设 1–32。默认不限时间和内容读取量，默认按 512 MiB 估算扫描记录、映射和缓冲区预算，不限制整个进程的驻留内存。超时、读取或内存预算不足分别返回 `TIMEOUT`、`READ_BUDGET_EXCEEDED`、`MEMORY_BUDGET_EXCEEDED`，退出码 1，停止安排后续工作。`data.remainingScope` 在规划阶段列出需要重扫的请求范围，执行阶段列出中断目标及后续目标。
- `summary.fingerprintHits` 和 `fullHashHits` 统计复用次数。`summary.hashReadBytes` 只统计新读取的摘要数据。执行前为每个目标预留文件长度四倍的读取量，`execution.verificationReadBytes` 单列前后两次比较双方的实际读取量。
- 主要 JSON 字段：`mode`、`dryRun`、`execute`、`readonly`、`scope`、`strategy`、`timings`、`summary`、`volumeEstimates`、`files`、`hardlinks`、`contentGroups`、`plannedClones`、`skipped`、`warnings`、`notes`、`operationStats`。`--json` 载荷符合 `schemas/yugfs-cli-v1.schema.json` 的 `$defs.DedupPlan`；取消时退出码 130 且 `data` 为 `$defs.DedupFailureData`。
- 示例（JSON 摘要片段，真实字段以 schema 为准）：
```json
{
  "schemaVersion": 1,
  "command": "dedup",
  "success": true,
  "status": "completed",
  "data": {
    "mode": "whole-file",
    "dryRun": true,
    "execute": false,
    "readonly": true,
    "summary": {
      "logicalDuplicateBytes": 24699,
      "alreadySharedBytes": 0,
      "plannedCloneBytes": 24576,
      "estimatedReclaimableBytes": 24576,
      "complete": true
    }
  }
}
```

---

## 2. 工作空间管理（`yugfs init` / `yugfs workspace`）

### `yugfs init`
```powershell
yugfs init [--repo 路径] [--root 同卷目录] [--dry-run] [--json]
```

### `yugfs workspace create`（默认 Lightweight 通用 COW）
无需 `.yug-workspace.toml`、Project Profiles、BuildFacts 或预先创建的 Baseline，同时支持 Git 仓库与普通非 Git 目录：

```powershell
# 默认轻量化工作空间（基于 HEAD；所有跟踪源码均交由原生 Git 检出，默认不继承 ignored 文件）
# 注：未发生实际块克隆（clonedBytes == 0）时，JSON 报告统一输出 requestedMode: "lightweight"、actualMode: "standard"、cloneSupported、cloneVerified: false、clonedBytes: 0、copiedBytes
yugfs workspace create [--repo 路径] [--name 名称] [--path 同卷路径] [--dry-run] [--json]

# 指定 Git 版本（--ref 与 --from 等价）
yugfs workspace create --name agent-a --ref <提交或分支> [--branch 已有分支 | --new-branch 新分支] [--dry-run] [--json]

# 派生当前已停写工作空间状态（含未提交修改与允许继承的未跟踪/ignored 文件；支持非 Git 普通目录）
yugfs workspace create --name agent-b --current `
  [--inherit-ignored none|safe|paths] [--inherit <相对路径>]... `
  [--allow-staged-flatten] [--allow-copy] [--dry-run] [--json]

# 从不可变 Snapshot 派生
yugfs workspace create --name agent-c --snapshot <快照ID或名称> [--branch 已有分支 | --new-branch 新分支] [--allow-copy] [--dry-run] [--json]

# 显式兼容模式（不支持 COW 或明确需要普通 Git Worktree 时）
yugfs workspace create --name plain-wt --mode standard [--from 版本] [--new-branch 新分支] [--dry-run] [--json]
```

> 兼容说明：
> - `yugfs workspace derive ...` 保留为指向同一通用派生实现的兼容别名。
> - 旧版显式参数组合（`--mode cached-copy|auto`、`--task`、`--baseline`、`--source --source-stable`、`--trust-config`）继续保持向后兼容。

### `yugfs workspace apply`（外部同卷 Worktree 状态继承）
面向外部工具（如 T3 Code）已创建的同卷 Git Worktree，默认采用 `SkipExisting` 冲突策略并结合目标 HEAD、Index（冲突 Index 报 `CONFLICTED_INDEX`）、暂存区改动、已有磁盘文件/目录及重解析点身份检查：
- 当目标目录已存在且未命中重解析点重定向时，安全进入该目录并仅继承其中尚不存在的文件，绝不覆盖、删除或修改已有用户文件、目录与跟踪源码；
- 执行期间通过持久化 `apply-intents` 记录与追加写所有权日志（`.journal.jsonl`）实时落盘每个目录、staging 与待发布文件的完整证明（`FileId + size + mtime + creationTime + ChangeTime + SHA-256`）；失败、取消或真实进程强杀后，恢复时必须先成功获取当前 Git 保护集合，在独占句柄下逐项复核完整证明后仅回滚确认属于本次操作且未被用户修改的文件、staging 与空目录，任何无法证明所有权或已被原地编辑的文件均保守保留（中断残留由 `yugfs workspace recover` 收敛）；
- 统一递归过滤敏感文件与临时锁文件：
```powershell
yugfs workspace apply --worktree <工作树路径> (--source <来源目录> | --snapshot <快照ID或名称>) `
  [--inherit-ignored none|safe|paths] [--inherit <相对路径>]... [--allow-copy] [--dry-run] [--json]
```

### `yugfs workspace settle`（外部同卷 Worktree 结算收尾采样）
面向外部 Worktree 销毁/结算前执行纯观测采样（不修改或删除任何业务文件），并在 SQLite 实际提交完成后如实返回 `persisted` 与四态 `persistenceStatus`（`persisted` / `partial` / `failed` / `disabled`）：
```powershell
yugfs workspace settle [--worktree <工作树路径>] [--deep] [--json]
```

> 统一模式与块克隆状态契约：`workspace create` / `derive` / `apply` / `list` / `info` / `stats` 统一区分 `requestedMode`（用户请求模式）、`actualMode`（实际执行模式）、`cloneSupported`（当前卷是否支持块克隆）、`cloneVerified`（本次是否真实发生块克隆）、`clonedBytes` 与 `copiedBytes`。当 `clonedBytes == 0` 时，绝不报告虚假的 `lightweight` 收益。

### `yugfs workspace stats` / `list` / `info` / `remove` / `recover` / `prune-git` / `lease`
```powershell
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

---

## 3. 不可变工作空间快照（`yugfs snapshot`）

```powershell
# 创建快照（须确认来源已停写；支持 Git 仓与非 Git 目录；自动保活 Git 提交并记录原始只读属性）
yugfs snapshot create [--repo 路径] [--source 路径] --source-stable [--name 名称] `
  [--scope current|tracked-only] [--inherit-ignored none|safe|paths] [--inherit <相对路径>]... `
  [--allow-copy] [--dry-run] [--json]

# 查询与深度完整性校验（--verify 执行流式 SHA-256 与清单摘要复核）
yugfs snapshot list [--repo 路径] [--all] [--json]
yugfs snapshot info <目标> [--repo 路径] [--all] [--verify] [--json]

# 恢复到新工作空间（绝不默认覆盖现有目录）
yugfs snapshot restore <目标> [--name 名称] [--path 同卷路径] [--repo 路径] [--all] [--allow-copy] [--dry-run] [--json]

# 安全删除、按保留数裁剪与异常恢复
yugfs snapshot remove <目标> [--repo 路径] [--all] [--dry-run] [--json]
yugfs snapshot prune [--repo 路径] [--all] [--keep N] [--dry-run] [--json]
yugfs snapshot recover [目标] [--repo 路径] [--all] [--dry-run] [--json]
```

---

## 4. 统一存储收益与历史统计（`yugfs stats`）

```powershell
# 按需聚合当前工作空间、快照、卷空间与 VHDX 宿主占用（纯只读，无常驻服务）
yugfs stats [--repo 路径] [--all] [--json]

# 启用 FSCTL_GET_RETRIEVAL_POINTERS 深度物理簇测量（区分逻辑字节、clonedBytes、测量完整度与真实共享物理簇）
yugfs stats --deep [--repo 路径] [--all] [--json]

# 本地 SQLite 历史统计查询、采样、版本对比、导出、状态诊断与裁剪
yugfs stats summary [--days N | --today] [--from 时间] [--to 时间] [--repo 路径] [--workspace ID] [--volume 卷ID] [--app-version 版本] [--operation 类型] [--group-by project|version] [--json]
yugfs stats history [--limit N] [--offset N] [--days N | --today] [--from 时间] [--to 时间] [--repo 路径] [--workspace ID] [--volume 卷ID] [--app-version 版本] [--operation 类型] [--json]
yugfs stats dedup [--id 操作ID] [--limit N] [--offset N] [--days N | --today] [--from 时间] [--to 时间] [--repo 路径] [--workspace ID] [--volume 卷ID] [--app-version 版本] [--operation 类型] [--json]
yugfs stats versions [--days N | --today] [--from 时间] [--to 时间] [--json]
yugfs stats compare <旧版本> <新版本> [--operation 类型] [--repo 路径] [--mode 模式] [--profile 构建模式] [--from-commit SHA] [--to-commit SHA] [--days N | --today] [--from 时间] [--to 时间] [--json]
yugfs stats capacity [--days N | --today] [--from 时间] [--to 时间] [--volume 卷ID] [--json]
yugfs stats sample [--repo 路径] [--all] [--deep] [--json]
yugfs stats export [--days N | --today] [--from 时间] [--to 时间] [--format jsonl|json]
yugfs stats status [--json]
yugfs stats prune --before <YYYY-MM-DD|UTC毫秒> (--dry-run | --yes) [--json]
```
> 口径说明：
> - 多项目共享同一工作卷时，`stats summary --repo <项目>` 不将整卷容量及变化归属于单个项目（`capacityScope: "shared-volume-unattributed"`），请使用 `stats capacity --volume <卷ID>` 查看卷级容量。
> - `workspace stats --deep` / `workspace settle --deep` 中的 `exclusivePhysicalClusterBytes` 仅表示指定测量范围内不与已测对照集共享的数据簇，不得直接视为删除后必然释放的磁盘空间。
> - 统计写入失败诊断独立持久化于 `<YUGFS_HOME>/stats/diagnostics.jsonl`，CLI 退出后仍可通过 `yugfs stats status --json` 追踪。

---

### 去重历史

`yugfs stats dedup --days 30 --json` 查询已有事件，不打开业务文件。用 `--id` 定位一次操作，或用 `--workspace` 查看包含该工作空间的整次操作。多工作空间的共享量不能全部归给其中一个工作空间。分页仅限制 `items`，其余汇总覆盖所选时间段和筛选条件。

- `totals.cowCreationClonedBytes` 统计成功的 clone、workspace.create 和 workspace.derive 克隆量。`cumulativeNewlySharedBytes` 累计去重执行中已复核的新增共享，包含中断前确认的区间。历史记录缺少确认值时只增加 `missingConfirmations`，不从提交量猜测收益。`daily` 按操作开始时间归入 UTC 日。
- `latestByScope` 按项目、工作空间集合与卷分别展示最近采样时间和映射共享量。计算方法是范围内去除硬链接别名后，已映射区间长度总和减去卷内物理并集。只覆盖有映射的文件，包含原有 COW 共享。两次各共享 64 KiB，期间重写了第一次的目标，累计可为 128 KiB，实际仍只共享 64 KiB。需要刷新时，对同一范围运行 `yugfs dedup --workspace ID1 --workspace ID2 --dry-run --json`。
- `items[].metrics.volumeSamples` 包含覆盖数、映射段分布与容量变化。执行后重新读取已提交目标的映射，其他文件沿用停写期间的扫描值。变化量均为结束减开始，物理并集减少为负。活跃、映射不完整或复测失败时不推算物理收益。卷剩余空间和宿主分配量包含其他进程及异步回收影响，无法采集时返回 null。
- `metrics.summary` 保留整文件统计，快速指纹和完整哈希的命中分母分别见 `fingerprintCandidates` 和 `fullHashCandidates`。`metrics.hashReadBytes` 包含实验模式的块读取量，`verificationReadBytes` 单独计量。CPU 和 I/O 为进程计数差，工作集峰值是进程启动以来的峰值。
- `comparisons` 只列出至少两个构建都有完整成功样本的分组。匹配范围、操作、策略、构建配置、运行环境、扫描规模、预计收益和索引命中数，按构建列出样本量和耗时分位数。少于 20 次标记样本较少。相同的聚合条件无法证明文件内容、系统负载和缓存状态相同。

## 5. 受管工作卷管理（`yugfs volume`）

```powershell
yugfs volume list [--json]
yugfs volume info <volume-id> [--json]
yugfs volume compact-preflight <volume-id> [--home <登记目录>] [--json]                             # 纯只读预检，绝不卸载/压缩
yugfs volume create <宿主目录> --size <N>GB|<N>GiB [--sparse | --no-sparse] [--auto-mount] [--json]  # 需管理员；默认 --sparse
yugfs volume mount <volume-id> [--home <登记目录>] [--json]                                         # 需管理员
yugfs volume recover [--dry-run] [--home <登记目录>] [<ID>] [--json]                                # 完整核验需管理员
yugfs volume automount enable|disable|status <volume-id> [--json]                                   # enable/disable 需管理员
```
> 稀疏 VHDX 说明：`volume create` 默认创建稀疏动态 VHDX（`--sparse`），在保持卷读写挂载的同时依赖 Windows/NTFS/ReFS 原生路径自动回收宿主盘已释放空间（无常驻服务）；需要传统非稀疏动态 VHDX 时可显式传 `--no-sparse`。已有普通动态 VHDX 保持原样兼容，不会被自动转换。`volume list/info` 与 `doctor` 分别汇报 `volumeUsedBytes`（卷内使用量）、`imageLength`（VHDX 逻辑大小）与 `hostAllocatedBytes`（宿主实际分配空间）。

---

## 6. 历史 Baseline 兼容命令（`yugfs baseline`）

保留用于读取、应用、清理与恢复历史 `.yug/baselines/` 数据（不自动解释为完整 Snapshot）：
```powershell
yugfs baseline create|list|info|remove|prune|recover|apply ...
```

---

## 7. 正式 JSON Schema（v1）与退出码

- 正式契约：[schemas/yugfs-cli-v1.schema.json](../../schemas/yugfs-cli-v1.schema.json) · [schemas/README.md](../../schemas/README.md) · 自动化回归：[crates/cli/tests/contract.rs](../../crates/cli/tests/contract.rs)。
- 顶层信封：`{ schemaVersion: 1, operationId, command, success, status, data, error, warnings }`。
- `--json` 时 `stdout` 仅输出单个 JSON 对象，进度与诊断走 `stderr`；上层严禁解析中文文案。

| 退出码 | 典型错误码 | 含义 |
|---:|---|---|
| `0` | 无 | 成功（含 `--dry-run`） |
| `1` | `ACCESS_DENIED`、`SOURCE_CHANGED`、`FILE_IN_USE`、`DISK_FULL`、`SNAPSHOT_TAMPERED`、`BASELINE_TAMPERED`、`CONFLICTED_INDEX`、`STAGED_CHANGES_UNSUPPORTED`、`DIRTY_WORKSPACE`、`UNSAVED_COMMITS`、`UNKNOWN_IGNORED_FILES`、`WORKSPACE_IN_USE`、`WORKSPACE_LOCKED`、`AMBIGUOUS_TARGET`、`*_NOT_FOUND` | 运行时/业务阻断错误 |
| `2` | `INVALID_ARGUMENT` | 参数非法或互斥冲突 |
| `3` | `TARGET_EXISTS` | 目标路径、文件或镜像已存在 |
| `4` | `VOLUME_MISMATCH`、`CLONE_UNSUPPORTED`、`UNSUPPORTED_FILE` | 跨卷、不支持块克隆或特殊文件（如外部硬链接）被拒 |
| `5` | `PATH_UNSAFE` | 敏感路径、路径穿越、目录嵌套或受管卷脱挂/身份替换 |
| `130` | `CANCELLED` | 用户或控制台信号取消 |
