# 团队日常运维与故障恢复手册

本手册面向在团队或个人长期开发环境中维护 `YuG-Agents-FS` 受管工作卷、工作空间与不可变 Baseline 的运维与开发人员。

---

## 1. 权限分工边界

| 操作类别 | 所需权限 | 说明 |
|---|---|---|
| `volume create` | **管理员** | 创建动态 VHDX、初始化 GPT、格式化 ReFS 并建立目录挂载点（加 `--auto-mount` 可同步注册开机自动挂载） |
| `volume mount` | **管理员** | Windows 重启后恢复已登记受管卷的目录挂载 |
| `volume automount enable/disable` | **管理员** | 开启或关闭受管卷的 Windows 任务计划程序开机自动挂载 |
| `volume recover` | 普通用户可做有限只读预览；**完整核验与补登记需管理员** | 读取底层 VHD 句柄校验 `VirtualDiskId` 与磁盘区段需管理员权限 |
| `doctor`、`volume list/info`、`volume automount status`、`volume compact-preflight`、`clone`、`init`、`workspace *`、`snapshot *`、`stats`、`baseline *` | **普通用户即可** | 卷挂载完成后，所有日常操作与状态查询无需管理员权限；跨进程协调锁已支持跨权限协同 |

> [!TIP]
> 建议仅在首次建卷、重启重挂或执行受管卷恢复核验时打开管理员终端，日常开发与 Coding Agent 运行一律使用普通用户权限终端。

---

## 2. 登记目录一致性（`YUGFS_HOME`）

- 默认登记目录：`%LOCALAPPDATA%\YuG-Agents-FS`（记录受管卷正式登记 `<volume_id>.json`、建卷操作日志 `journals/`、宿主建卷锁 `locks/` 与工作空间租约 `leases/`）。
- 若通过环境变量 `YUGFS_HOME` 指定了自定义登记目录，**后续所有查询、重挂、恢复、工作空间与基线命令都必须沿用同一 `YUGFS_HOME`**（`volume mount` / `volume recover` 也支持通过 `--home` 显式传入）。
- **构建产物与测试卷隔离**：若在源码仓库内测试受管卷，请将受管镜像与登记目录放在独立的持久化目录（不要放在 `target/` 下），避免执行 `cargo clean` 时误删镜像或登记记录。

---

## 3. 系统重启后恢复挂载与开机自动挂载

Windows 重启后，动态 VHDX 镜像默认处于**未挂载（Detached）**状态。此时挂载目录入口可能仍表现为普通空文件夹，但 `yugfs` 会通过卷身份核验自动阻断写入，不会误写入宿主盘。

### 3.1 开启开机自动挂载（推荐）

可在建卷时直接加 `--auto-mount`，或对已有受管卷在**管理员终端**执行一次：

```powershell
yugfs volume automount enable <volume-id>
```

该命令通过 Windows Task Scheduler 2.0 原生接口在 `\YuG-Agents-FS\Mount-<volume-id>` 注册系统启动任务：
- 以 `NT AUTHORITY\SYSTEM` 最高权限静默运行，直接调用当前 `yugfs.exe volume mount <volume-id> --home <登记目录>`（不经过外部 shell）；
- 允许电池供电开机运行，失败最多自动重试 3 次，普通用户可通过 `yugfs volume automount status <volume-id>` 查看任务状态；
- 若之后移动或替换了 `yugfs.exe` 位置，`yugfs doctor` 会发出提醒，管理员重新执行一次 `yugfs volume automount enable <volume-id>` 即可更新路径；
- 如需关闭，管理员执行 `yugfs volume automount disable <volume-id>`。

### 3.2 手动恢复挂载步骤

1. 普通或管理员终端运行诊断，确认未挂载的受管卷 ID：
   ```powershell
   yugfs doctor
   yugfs volume list --json
   ```
2. 在**管理员终端**执行恢复挂载：
   ```powershell
   yugfs volume mount <volume-id> --json
   ```
3. 核对返回结果中 `mounted: true` 且 `blockRefcounting: true`。此操作仅核验 `VirtualDiskId`、磁盘区段与卷 GUID 并恢复目录映射，**绝不会重新格式化**，原有项目、基线与工作空间数据完好保留。

---

## 4. 双侧容量预警、稀疏 VHDX 在线自动回收与离线压缩

### 4.1 为什么必须同时监控 ReFS 卷内与宿主 NTFS 双侧空间？
- 删除工作空间、Snapshot 或旧基线后，失去最后引用的数据块会在 **ReFS 卷内部立即释放并可复用**。
- **新建稀疏动态 VHDX（`volume create` 默认 `--sparse`）**：`yugfs` 为镜像设置 NTFS 稀疏位并通过原生参数 `OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS`（`0x400`）打开/挂载；在保持卷读写挂载且**不引入常驻服务**的前提下，ReFS/NTFS 会在删除后由操作系统原生自动将已释放簇归还给宿主磁盘（不会影响仍被其他工作空间引用的共享 COW 数据块）。
- **既有普通动态 VHDX（或显式 `--no-sparse` 创建）**：为避免风险，**`yugfs` 绝不擅自转换已有普通 VHDX**；这类镜像在宿主 NTFS 分区上的实际分配空间不会自动收缩，需要借助 `volume compact-preflight` 与离线 `Optimize-VHD` 回收。
- 无论稀疏还是普通动态 VHDX，均须同时监控**三个独立指标**：`volumeUsedBytes`（卷内使用量）、`imageLength`（镜像逻辑大小）与 `hostAllocatedBytes`（宿主实际分配空间）；若底层宿主 NTFS 剩余空间耗尽，写入仍会失败。

### 4.2 内置双侧容量阈值与预检行为
`yugfs` 已将双侧容量评估接入 `doctor`、`volume create`、`workspace create`、`baseline create` 与 `baseline apply`：

| 检查维度 | 告警阈值（`risk: "warning"`） | 硬阻断阈值（`risk: "blocked"` → `DISK_FULL`） | 典型 `issues[].code` |
|---|---|---|---|
| **ReFS / 目标卷内剩余空间** | 操作后剩余 `< 5 GiB` | 剩余 `< 512 MiB` 或 `< 需求 + 512 MiB` | `VOLUME_SPACE_LOW` / `VOLUME_SPACE_INSUFFICIENT` |
| **宿主 NTFS 剩余空间（受管 VHDX）** | 操作后剩余 `< 10 GiB` | 剩余 `< 1 GiB` 或 `< 需求 + 1 GiB` | `HOST_SPACE_LOW` / `HOST_SPACE_INSUFFICIENT` |
| **动态 VHDX 分配膨胀** | 宿主实际分配 `≥ 4 GiB`、大于卷内实际占用 `2x` 且估算可回收 `≥ 2 GiB`（稀疏卷按 `CompressedFileSize` 真实宿主分配量判定） | 仅告警不硬阻断 | `VHDX_BLOAT` |

触发硬阻断时，命令会拒绝写入并返回 `error.code: "DISK_FULL"`，同时在 JSON `data` 中附带完整 `CapacityReport` 供运维或编排脚本判断具体瓶颈在卷内还是宿主盘。

### 4.3 日常巡检、Compact 安全预检与离线安全压缩
定期执行：
```powershell
yugfs doctor --json
yugfs stats --deep --json
yugfs volume info <volume-id> --json
yugfs volume compact-preflight <volume-id> --json
```
重点关注：
- `managedVolumes[].capacity` 中的 `risk`、`volumeUsedBytes`、`volumeFreeBytes`、`imageLength`、`hostAllocatedBytes`、`hostFreeBytes`、`bloatRatio`、`reclaimableEstimateBytes`、`imageSparse`、`isPhysicalDevDrive` 与 `suggestions`；
- `volume compact-preflight` 输出的 `canCompact`、`activeLeases`、`activeLocks` 与 `blockers`（该命令纯只读，绝不会卸载或压缩 VHDX）。
- 对于稀疏 VHDX（`imageSparse: true`），日常删除后通常无需离线压缩（删除后系统会在数十秒内原生回收）；仅当传统非稀疏 VHDX（`imageSparse: false`）膨胀明显或稀疏卷长期运行后仍出现高膨胀告警且确认需要彻底紧缩时，再严格按以下顺序手工离线压缩：
1. **先清理卷内冗余数据**：移除不再使用的工作空间（`yugfs workspace remove`）、过期快照（`yugfs snapshot prune --keep N`）与过期旧基线（`yugfs baseline prune --keep N`）。
2. **确认零占用**：重新执行 `yugfs volume compact-preflight <volume-id> --json` 确认 `activeLeases == 0` 且 `activeLocks == 0`，并关闭所有访问该卷的 IDE、终端、构建进程与 Agent。
3. **安全卸载镜像**（管理员 PowerShell）：确认安全分离 VHDX（`Dismount-VHD -Path <storage.vhdx>`），切勿在仍有写入或挂载异常时强行断开。
4. **执行离线压缩**（管理员 PowerShell）：
   ```powershell
   Optimize-VHD -Path "D:\YuG-Workspaces\storage.vhdx" -Mode Full
   ```
5. **重新挂载恢复使用**：
   ```powershell
   yugfs volume mount <volume-id>
   ```

> [!CAUTION]
> **严禁在挂载状态下强行压缩、移动或直接删除 `storage.vhdx` 镜像文件！** 强制分离可能导致重挂后文件系统数据损坏（详见 [原生卷实验反例](../archive/experiments/native-volume.md)）。若机器条件允许，长期高强度使用推荐直接划分物理分区作为 Windows Dev Drive（ReFS），可彻底避免动态 VHDX 膨胀。

---

## 5. 工作空间安全删除故障处置

非 `--force` 模式下，`yugfs workspace remove` 会执行多项数据保护拦截。遇到拒绝时，请先用只读详情定位具体原因，**不要习惯性直接加 `--force`**：

```powershell
yugfs workspace info <目标> --json
```

### 5.1 未保存的 detached HEAD 提交（`UNSAVED_COMMITS`）
- **原因**：`headPreservation` 为 `unsaved-detached`（或 `unknown`），表示工作空间处于游离头指针状态且当前提交未被任何本地分支、标签或远程引用指向，直接删除会导致提交变成悬空对象并在后续 GC 中永久丢失。
- **处置步骤**：
  1. 在工作空间内核实提交内容：
     ```powershell
     git -C "<工作空间路径>" log -n 5 --oneline
     ```
  2. 需要保留成果时，创建本地分支保存该提交：
     ```powershell
     git -C "<工作空间路径>" switch -c <新分支名>
     # 或在主仓直接按 commit OID 建分支：
     git -C "<主仓路径>" branch <新分支名> <actualHead>
     ```
  3. 建分支后再重新执行 `yugfs workspace remove <目标>`（注意不要加 `--delete-branch`）。
  4. 若明确确认要放弃该提交，再显式执行 `yugfs workspace remove <目标> --force`。

### 5.2 未知忽略文件或敏感文件拦截（`UNKNOWN_IGNORED_FILES`）
- **原因**：工作空间存在被 `.gitignore` 忽略、但**未登记为受管缓存路径**的文件（例如 `.env`、本地密钥、手工调试数据或用户自行生成的非受管构建目录），或受管缓存目录内检测到敏感文件。
- **处置步骤**：
  1. 查看 `yugfs workspace info <目标> --json` 中的 `unknownIgnoredCount`、`unknownIgnoredSample` 与 `managedCachePaths`。
  2. 检查对应目录，将 `.env`、凭据、手工数据或日志移走备份；若是临时垃圾文件可自行清理。
  3. 再次执行 `yugfs workspace remove <目标>`；若已人工确认整目录均可丢弃，可显式使用 `--force`。
  4. 若遇到 `DIRTY_WORKSPACE`（`trackedModifiedCount > 0` 或 `untrackedCount > 0`），先在工作空间执行 `git status` 提交、储藏或移走改动后再删除。

### 5.3 活跃租约、构建锁与 Git 锁处置（`WORKSPACE_IN_USE` / `FILE_IN_USE` / `WORKSPACE_LOCKED`）
- **原因**：
  - 存在活跃协作式外部租约（`activeLeases` 非空，`usageState: "leased"`）；
  - 检测到活跃构建锁（如 `target/.cargo-lock` 或子 profile 锁，`activeBuildDetected: true`、`usageState: "building"`）；
  - 当前终端工作目录正位于目标工作空间内（`FILE_IN_USE`）；
  - Git Worktree 被 `git worktree lock` 锁定（`WORKSPACE_LOCKED`）。
- **处置步骤**：
  1. 查看当前活跃租约：
     ```powershell
     yugfs workspace lease list <目标> --json
     ```
  2. 核对 `holder`、`purpose`、`pid` 与 `active` 字段：等待对应任务结束并自然释放；若确认持有方已不再需要占用，由持有方或运维执行释放：
     ```powershell
     yugfs workspace lease release <目标> <租约ID>
     ```
  3. 若为活跃构建锁，请等待 `cargo` 等构建进程退出；若为终端目录占用，先 `cd` 切出目标目录；若为 Git 锁定，核实后执行 `git -C "<主仓>" worktree unlock "<路径>"`。
  4. **边界说明**：协作式 Lease 与构建锁探测仅覆盖接入 `yugfs` 的调用方及已知构建锁文件，**无法拦截任意未接入外部进程**（如后台打开文件的编辑器或自定义脚本）。清理前仍需确认无外部任务仍在写入。

---

## 6. 受限 Git 全局清理运维流程（`workspace prune-git`）

为避免误删其他工具（如 T3 Code、IDE）创建或位于离线/未挂载卷上的 Git Worktree，`workspace remove` 与 `workspace recover` 仅定向注销目标记录，**绝不静默调用仓库级 `git worktree prune`**。

当需要清理仓库中残留的失效 Git Worktree 元数据时，严格遵循两步流程：

1. **先只读预览并核查归属**：
   ```powershell
   yugfs workspace prune-git --repo "<主仓路径>" --dry-run --json
   ```
   逐条检查 `data.candidates[]`：
   - `managedByYugfs: true`：属于 YuGFS 登记记录对应的工作树；
   - `managedByYugfs: false`：属于**外部工具创建或当前离线/未挂载卷**上的工作树（此时 `warnings` 会发出高风险提醒）。
2. **确认不会误伤外部或离线 Worktree 后显式执行**：
   - 若列表中存在未挂载受管卷上的 Worktree，应先恢复挂载对应受管卷，而不是执行 prune；
   - 确认所有候选均可安全修剪后，显式传入 `--yes` 执行：
     ```powershell
     yugfs workspace prune-git --repo "<主仓路径>" --yes --json
     ```

---

## 7. Volume Operation Journal 故障恢复流程（`volume recover`）

每次执行 `yugfs volume create` 前，引擎都会先持有宿主目录互斥锁（`<YUGFS_HOME>/locks/`）并在 `<YUGFS_HOME>/journals/<operationId>.json` 持久化阶段操作日志。若建卷过程中遭遇进程强杀、异常中断或 `doctor` 提示存在未清理的建卷日志，请按以下流程恢复：

### 7.1 标准恢复步骤

1. **只读预览诊断结果**（完整虚拟磁盘核验请使用管理员终端）：
   ```powershell
   yugfs volume recover --dry-run --json
   # 若使用非默认登记目录，可显式指定 --home：
   yugfs volume recover --dry-run --home "<登记目录>" --json
   ```
2. **按分项 `action` 与 `kind` 核对现场**：
   - `action: "skipped"`（`healthy` / `in-progress`）：健康受管卷或正有并发建卷锁持有中，自动跳过；
   - `action: "would_recover"`：满足严格安全条件，可由命令自动幂等修复（见下表）；
   - `action: "manual_required"`：存在风险或身份不确定，必须先人工核查（见 7.2）。
3. **执行安全自动恢复**（确认预览结果无误后移除 `--dry-run`）：
   ```powershell
   yugfs volume recover --json
   # 如需仅针对单个卷或操作日志恢复，可追加 ID：
   yugfs volume recover <volume-id|operation-id> --json
   ```

仅以下两类场景会被自动恢复：
- `incomplete-before-vhdx`：中断发生在创建 VHDX 之前、磁盘无残留镜像且挂载目录无用户数据 → 仅清理过期操作日志，不删除任何目录。
- `mounted-unregistered`：已挂载未登记卷经实时交叉核验，确认宿主目录 ID、镜像文件 ID、挂载入口 ID、`VirtualDiskId`、`BusType == 15`、GPT 分区表、卷 GUID、磁盘区段及 ReFS 块克隆能力全部与日志匹配，且不违反用户数据保护规则 → 原子补写正式登记 `<volume_id>.json` 并清理操作日志。

### 7.2 各类 `manual_required` 场景的安全处置原则

> [!CAUTION]
> **核心铁律**：`volume recover` 绝不自动删除 `storage.vhdx`、绝不重新格式化或重新分区、绝不强制卸载、绝不自动删除或覆盖损坏的登记记录与操作日志。人工处置时同样必须先确认数据归属，严禁盲目覆盖或强删。

| `kind` | 现场含义 | 安全人工处置原则 |
|---|---|---|
| `unregistered-vhdx` | 存在未登记且未附加的 `storage.vhdx`（多见于刚建镜像即中断或重启残留） | 核实镜像是否为空或无有效业务数据；确认无需保留后再手工删除 `storage.vhdx` 与对应操作日志，然后重新 `volume create` |
| `attached-unmounted-disk` | 虚拟磁盘已附加（可能处于 RAW / 已初始化 / 已分区 / 已格式化阶段），但未挂载且未登记 | 在磁盘管理或管理员 PowerShell 中核查盘号、分区与内容，确认无有效数据后安全分离虚拟磁盘（`Dismount-VHD`）并清理残留文件，再重建 |
| `unregistered-volume` | 发现无正式登记且无操作日志的受管布局挂载卷（末级目录为 `yugfs.volume`，卷内为空） | 缺少对象身份基线，不可盲目补登记；核实来源是否属于其他 `YUGFS_HOME` 登记目录，确认后再决定切回原 `YUGFS_HOME` 或手工安全卸载 |
| `unregistered-with-user-data` | 未登记挂载点或空挂载目录中检测到非系统用户文件 | **最高优先级保护用户数据**：严禁删除、格式化或强制卸载，先完整备份并核实目录内用户文件归属后再手工处理 |
| `corrupted-record` / `corrupted-journal` | `<volume_id>.json` 或 `journals/<op_id>.json` JSON 损坏或校验失败 | 保留原损坏文件作为排查依据，对照宿主目录与当前磁盘状态人工修复或重建登记，切勿直接删除 VHDX |
| `identity-mismatch` | 宿主目录、VHDX 镜像、挂载入口、`VirtualDiskId`、卷 GUID、磁盘区段或总线类型与记录不一致 | 疑似目录/镜像被替换或指向非预期卷/物理盘；立即停止自动化操作，逐项核实路径与磁盘归属，绝不强行覆盖登记 |

---

## 8. 工作空间、External Apply、Snapshot 与基线中断恢复流程

当 `workspace create`、`workspace apply`、`snapshot create`、`baseline create` 或大目录传输因 `Ctrl+C`、`Ctrl+Break` 或进程崩溃中断时：

1. **先只读预览残留范围**（绝不盲目手工 `rm -rf`）：
   ```powershell
   yugfs workspace recover --dry-run --json
   yugfs snapshot recover --dry-run --json
   yugfs baseline recover --dry-run --json
   ```
2. **核对输出**：确认待清理项仅包含未完成（`Creating` / `Incomplete` / `Failed`）的残缺对象、孤立暂存目录与未完成的 External Apply `apply-intents` 记录。
3. **执行安全清理**：
   ```powershell
   yugfs workspace recover --json
   yugfs snapshot recover --json
   yugfs baseline recover --json
   ```

### 恢复安全保护机制
- **默认保护用户成果**：已处于 `Ready` 状态、持活跃锁或活跃租约中、含未提交修改/未知忽略文件/未保存 detached 提交的工作空间不会被自动删除。
- **External Apply 精准回滚**：`workspace recover` 读取 `<root>/.yug/apply-intents/*.json`，核验目标目录 `Id` 后仅清理对应 `.yugfs-b-<op_id>-*` 暂存文件，并仅删除对象 `Id` 仍匹配且未命中目标 Git HEAD/Index/暂存保护集合的本次新建文件与空目录；已被用户替换的文件或原本存在的目录绝不删除。
- **损坏记录保护**：若检测到登记记录文件损坏，引擎会自动暂停孤立临时目录清理并明确报错，防止误删归属不明的数据。
- **创建失败现场核对**：若 `workspace create` 失败，请检查返回 JSON 中 `data.workspace` 下的 `directoryCreated`、`workspaceCreated`、`sourceReady`、`cacheComplete` 以及 `transfers[].plan.published` 和 `data.failure`，确认 Git 登记与清理状态后再重试。

---

## 9. Snapshot 与旧 Baseline 完整性校验及篡改处置

### 9.1 不可变性保证边界
受管 Snapshot 与历史 Baseline 共享 `workspace/immutable/` 基础设施，发布后均采用三层保护：
- **逻辑不可变**：仅用于只读派生与恢复，严禁在 `.yug/snapshots/` 或 `.yug/baselines/` 目录内原地构建或写入；
- **OS 只读属性保护**：发布时设置 `FILE_ATTRIBUTE_READONLY`（Snapshot 额外记录原始只读文件列表 `originalReadonlyPaths`，派生/恢复时清除保护只读并准确恢复原始只读文件）；
- **流式 SHA-256 内容摘要与清单防篡改投影**：发布时计算树内容摘要与清单摘要，派生、恢复及 `--verify` 巡检时在共享读锁下复核（绝不仅凭文件大小、mtime 或只读位跳过校验）。

### 9.2 主动完整性巡检
```powershell
yugfs snapshot info <快照ID或名称> --verify --json
yugfs baseline info <基线ID或名称> --verify --json
```
核查结果：
1. **完整通过**：返回退出码 `0`，`integrityVerified: true`。
2. **检测到篡改（`SNAPSHOT_TAMPERED` / `BASELINE_TAMPERED`）**：返回退出码 `1`，自动阻断后续派生或恢复，并在 `data` 中附带差异明细。
3. **旧版基线兼容告警**：缺少内容摘要的历史 Baseline 返回 `integrity.legacyDigestMissing: true` 与显式警告，建议逐步迁移至 Snapshot。

### 9.3 篡改后的安全处置步骤
1. **停止复用**：被篡改的 Snapshot/Baseline 已被自动阻断，切勿手工修改登记 JSON 绕过校验。
2. **排查外部写入来源**：确认是否有构建命令、IDE 索引或脚本误指向了 `.yug/snapshots/` 或 `.yug/baselines/`。
3. **移除损坏对象并重建**：
   ```powershell
   yugfs snapshot remove <快照ID或名称> --dry-run --json
   yugfs snapshot remove <快照ID或名称> --json
   yugfs snapshot create --source "<干净已停写工作树>" --source-stable --name "<名称>" --json
   ```
