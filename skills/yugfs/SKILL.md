---
name: yugfs
description: >-
  在 Windows ReFS 卷上使用 yugfs CLI 管理通用轻量化工作空间（workspace）、工作空间快照（snapshot）、
  受管工作空间主动去重（dedup）、真实物理存储收益分析（stats）、同卷写时复制块克隆（clone）与受管工作卷诊断（doctor / volume）。
  当用户明确要求使用 yugfs、在 ReFS 卷上并发运行多个 Agent 工作空间、派生或快照工作空间、
  分析或离线去重多工作空间重复占用、排查 yugfs 创建/移除/恢复失败，或检查/管理受管 ReFS 卷时触发；普通单目录 Git 分支操作无需触发。
metadata:
  version: 0.7.0
  type: skill
---

# yugfs 通用轻量化工作空间引擎使用规范

YuGFS 是基于 Windows ReFS Block Cloning 的**通用轻量化工作空间引擎**，核心目标是在不改变现有开发流程的前提下，快速派生独立可写的工作空间并降低多 Agent 并行开发时的重复物理存储占用。

## 核心原则

1. **技术栈无关，默认优先使用通用 Lightweight**：
   - 不根据编程语言（Rust / .NET / Node / Python / Go / 未知技术栈）决定是否启用 COW。
   - 不根据是否存在全局缓存（`huacnlee/cargo`、`sccache`、NuGet、pnpm）决定切换 `standard`。
   - Git 仓库与普通目录均可直接派生。构建依赖由项目自己的工具恢复，只有明确需要时才用 `--inherit-ignored paths --inherit <相对路径>`。
2. **外部工具透明共存**：
   - 创建工作空间后，直接在目标路径运行项目原有开发命令（`cargo build/test/run`、`dotnet restore/build/test`、`npm`/`pnpm` 等）。
   - 严禁修改外部工具命令、环境变量、全局配置或重定向全局缓存目录；外部工具继续按自身机制管理缓存。
   - 若项目已有高效全局缓存（如 `huacnlee/cargo`），YuGFS 没有明显额外空间收益属于正常情况，不代表创建失败。
3. **机器调用一律加 `--json`，变更前先 `--dry-run`**：
   - 先用 `yugfs --version --json` 核对版本，并可随时用 `yugfs <命令> [子命令] --help [--json]` 查参数。以下参数与字段适用于 `schemaVersion: 2`。若本机版本不同，先核对该版本的命令帮助，不能套用新版契约。读取 stdout 的单个 JSON 对象，依据退出码、`success`、`error.code`、`data` 和 `warnings` 判断结果。
   - 正式执行后**一律使用实际返回的 `data.path` 与 `data.workspaceId`**，严禁复用 `--dry-run` 预览生成的路径或 ID。
4. **安全与正确性红线**：
   - 必要文件无法安全处理时必须失败或明确报告，不得静默跳过或静默降级为大规模物理复制。
   - 绝不擅自执行管理员建卷/重挂/卸载/压缩 VHDX；绝不手工 `rm -rf` 或静默 `git worktree prune` 清理残缺空间；不未经确认滥用 `--force` 或 `--source-stable`。

---

## 标准执行流程

### 第一步：环境与卷能力诊断

```powershell
yugfs doctor --json
```

核对 `data.currentVolume`：可用 COW 条件为 `fileSystem == "ReFS"` **且** `blockRefcounting == true`。
- **当前目录不在可用 ReFS 卷（如在 NTFS）**：
  - 同卷 ReFS 块克隆要求来源与目标位于同一 ReFS 卷，不能跨卷使用 COW。
  - 若 `managedVolumes` 存在 `mounted == false` 的卷，提示用户以管理员终端执行 `yugfs volume mount <volume-id>`（或 `yugfs volume automount enable <volume-id>`）。
  - 仅需兼容普通 Git Worktree 时，可显式使用 `--mode standard`。
- 关注 `warnings` 与 `managedVolumes[].capacity`（宿主 NTFS 剩余空间、VHDX 膨胀比 `bloatRatio`、未清理建卷日志）。

### 第二步：创建轻量化工作空间（默认模式）

明确区分三种派生语义（互斥）：

| 意图 | 命令 | 说明 |
|---|---|---|
| **指定 Git 版本（默认）** | `yugfs workspace create --name agent-a [--ref HEAD\|develop]` | 所有跟踪源码均交由原生 Git 检出保证 CRLF/attributes/filter/LFS/submodule/大小写正确；默认不继承 ignored 文件（未发生实际块克隆时如实报告 `requestedMode: "lightweight"`、`actualMode: "standard"`、`cloneSupported`、`cloneVerified: false`、`clonedBytes: 0`） |
| **派生当前工作空间状态** | `yugfs workspace create --name agent-b --current [--inherit-ignored safe]` | 在协作式来源 Lease 与递归元数据指纹复核下捕获当前源码、未提交修改及允许继承的未跟踪/ignored 文件（全树递归过滤 `.git`/`.env*`/密钥及临时锁文件，拒绝冲突 Index 与中途变更） |
| **从不可变 Snapshot 派生** | `yugfs workspace create --name agent-c --snapshot v1` | 已有快照可反复派生，创建快照前必须停写来源（发布前对暂存树二次校验 SHA-256；按需使用，非前置条件） |
| **显式兼容模式（Standard）** | `yugfs workspace create --name agent-d --mode standard` | 仅在同卷且只需要普通 Git Worktree 时使用 |

先预览再执行：

```powershell
yugfs workspace create --name agent-a --ref HEAD --new-branch feat/a --dry-run --json
yugfs workspace create --name agent-a --ref HEAD --new-branch feat/a --json
```

- 为外部工具（如 T3 Code）已建好的同卷 Git Worktree 安全继承非跟踪状态（默认 `SkipExisting`，检查目标 HEAD/Index/暂存改动与重解析点身份；目标目录已存在时安全进入并仅继承其中尚不存在的文件，绝不覆盖已有用户文件与跟踪源码；通过持久化所有权日志与独占句柄 SHA-256 核验保障强杀后的安全恢复，无法证明所有权或已被原地修改的文件必保留，中断残留通过 `yugfs workspace recover` 收敛）：
  ```powershell
  yugfs workspace apply --worktree <路径> --source <来源> --dry-run --json
  yugfs workspace apply --worktree <路径> --snapshot <快照ID或名称> --dry-run --json
  yugfs workspace settle --worktree <路径> --deep --json
  ```
- **创建成功后**：核对 `data.workspaceId`、`data.path`、`data.requestedMode`、`data.actualMode`、`data.cloneVerified`、`data.clonedBytes` 与 `data.stats`，**后续所有编辑、构建与测试必须显式在 `data.path` 下执行**。

### 第三步：Snapshot（可选，按需使用）

仅在需要保存可重复派生的稳定状态时使用 Snapshot（不捕获进程内存、运行中服务或项目外全局缓存）：

```powershell
# 从已停写来源创建不可变 Snapshot（自动保持 Git 对象可达，并区分原始只读与保护只读属性）
yugfs snapshot create --name v1 --source . --source-stable --dry-run --json
yugfs snapshot create --name v1 --source . --source-stable --json

# 查询、完整性深度校验、恢复到新工作空间、淘汰与异常恢复
yugfs snapshot list --json
yugfs snapshot info v1 --verify --json
yugfs snapshot restore v1 --name restored --dry-run --json
yugfs snapshot prune --keep 5 --dry-run --json
yugfs snapshot recover --dry-run --json
```

### 第四步：查看存储收益、历史统计与诊断信息

```powershell
# 轻量整体统计（无额外扫描开销）
yugfs stats --json

# 深度物理簇测量（基于 FSCTL_GET_RETRIEVAL_POINTERS，核对 measurementComplete、peerFailedCount 与 caveats）
yugfs stats --deep --json
yugfs workspace stats <workspace-id-或外部路径> --deep --json

# 本地历史统计总览、去重历史、容量历史、版本性能对比与持久化诊断状态
yugfs stats summary --days 7 [--repo <路径>] [--volume <卷ID>] --json
yugfs stats dedup --days 7 [--repo <路径>] [--workspace <ID>] --json
yugfs stats capacity --days 7 [--volume <卷ID>] --json
yugfs stats compare <旧版本> <新版本> --operation workspace.derive --repo <路径> --json
yugfs stats sample --repo <路径> [--deep] --json
yugfs stats status --json

# VHDX 膨胀与安全 Compact 只读预检（不卸载、不压缩）
yugfs volume compact-preflight <volume-id> --json
```

> 口径红线：
> - 严禁将 `clonedBytes` 直接等同于净物理节省（`savedBytes`）；严禁将 `exclusivePhysicalClusterBytes` 直接视为删除后必然释放的磁盘空间（须核对 `measurementComplete`、`excludedItems` 与 `caveats`）。
> - 多项目共享同一工作卷时，不得将整卷容量及变化归属于单个项目；`workspace settle` 与 `stats sample` 须以 `persistenceStatus`（`persisted`/`partial`/`failed`/`disabled`）为准。
> - `stats compare` 须核对 `comparability`（`comparable`/`partial`/`incomparable`/`insufficient`），不得忽略工作量、存储模式或运行环境差异得出误导结论。

### 第五步：主动整文件去重（`dedup`，默认只读分析，显式离线执行）

用于整理多个受管工作空间在各自独立构建后产生的重复大文件（如构建产物、依赖副本），通过 ReFS 同卷块克隆回收重复物理簇，同时保持工作空间独立可写（COW）：

```powershell
# 1. 只读分析（不克隆、不修改文件，可使用可重建 SQLite 索引加速二次分析）
yugfs dedup --project <项目键> --dry-run --json
yugfs dedup --workspace <工作空间1> --workspace <工作空间2> --threads 4 --dry-run --json

# 2. 显式离线执行（必须先确认所选工作空间已全部停写，且必须显式指定 --project 或 --workspace）
yugfs dedup --workspace <工作空间1> --workspace <工作空间2> --execute --offline --threads 4 --json

# 3. 索引与资源预算控制（可选）
# --no-index / --rebuild-index  禁用或重建索引
# --timeout-ms N / --read-budget-bytes N / --memory-limit-bytes N
```

> 离线去重红线：
> - 默认策略为整文件（`whole-file`），执行阶段仅允许在已验证的 4 KiB 簇 ReFS 受管卷运行，且**不接受外部计划文件**，每次 `--execute --offline` 都会在工作空间锁内重新规划并在受保护句柄上做写前/写后逐字节比对与物理映射复核。
> - 严禁在构建或 Agent 写入进行中执行 `--execute --offline`；若目标存在活跃租约或被进程占用会拒绝或跳过。
> - 口径区分：`summary.estimatedReclaimableBytes` 仅为扫描范围内物理并集减少估算（不等同于卷内立即新增可用空间）；实际确认共享以 `execution.newlySharedBytes` 为准，跨次统计以 `stats dedup` 的 `totals.cumulativeNewlySharedBytes` 与 `latestByScope` 为准。

### 第六步：安全删除与异常恢复

1. 先查看工作空间状态与未保存提交：`yugfs workspace info <workspace-id> --json`。
2. **先切出目标目录并关闭占用进程**（否则返回 `FILE_IN_USE`）。
3. 先 `--dry-run --json` 再移除（优先传 `workspaceId` 避免同名冲突）：
   ```powershell
   yugfs workspace remove <workspace-id> --dry-run --json
   yugfs workspace remove <workspace-id> --json
   ```
4. 若曾遇 `Ctrl+C` 或崩溃中断，先预览再恢复（绝不手工 `rm -rf`）：
   ```powershell
   yugfs workspace recover --dry-run --json
   yugfs snapshot recover --dry-run --json
   ```

---

## 能力边界与不支持的场景

- **文件级 COW 非 OS 级原子目录快照**：`--current`（内置前后树指纹与 HEAD 复核）与 `snapshot create`（须显式传 `--source-stable`）均要求来源已停写，协作锁无法阻止未接入协议的外部进程写入，中途变更会拒绝并返回 `SOURCE_CHANGED`。
- **外部硬链接与未知重解析点**：指向来源目录外的硬链接（例如 pnpm 指向外部 `.pnpm-store` 的硬链接）与外部 Junction/Symlink 会被安全拒绝或跳过，绝不递归克隆外部缓存；此时直接使用默认 `--ref` 派生并在目标内运行原生 `pnpm install --offline` 即可透明共存。
- **.NET 路径绑定**：若继承 `obj/` 中的 `project.assets.json` 含源绝对路径，须在目标目录执行原生 `dotnet restore` 重建路径绑定，不可未经验证直接 `--no-restore`。
- **管理员权限红线**：`volume create`、`volume mount`、`volume automount enable/disable` 需管理员授权，严禁未经用户许可调用或卸载/压缩正在使用的 VHDX。

---

## 按需查阅的参考文档

- **全量 CLI 子命令参数、JSON 契约与错误码分流处置**：阅读 [cli-and-errors.md](references/cli-and-errors.md)
- **受管卷运维、VHDX Compact 预检、安全边界**：阅读 [config-and-ops.md](references/config-and-ops.md)
