# 受管工作卷管理设计（Volume Manager）

> [!NOTE]
> 本文档为 Volume Manager 核心设计规范（已完成落地，含 Volume Operation Journal、`volume recover` 实时身份核验、双侧容量与 VHDX 膨胀预检及 `volume automount`）。日常权限分工、系统重启后重挂及动态 VHDX 手动压缩流程请参见 [日常运维与恢复手册](../guides/operations.md)。

[总体系统架构](architecture.md) · [存储引擎](storage-engine.md) · [工作空间生命周期](workspace-lifecycle.md) · [M1 交接清单（归档）](../archive/milestones/m1-handoff.md) · [M0 基线（归档）](../archive/milestones/m0-design-and-validation-baseline.md#33-m1-工作卷管理) · [原生实验与失败记录](../archive/experiments/native-volume.md)

## 1. 交付范围

Volume Manager 管理受管动态 VHDX 虚拟磁盘及其挂载身份、建卷事务日志、异常恢复、开机自动挂载与双侧容量风险评估。Storage Engine 只接触经过核实的路径、卷和文件对象，独立检查存储能力。两者都可以通过 `yugfs-core` 调用，CLI 不直接操作磁盘。用户已有的物理 ReFS 卷（如 Dev Drive）可直接作为存储位置，默认只探测，不接管其生命周期。

| 命令示例 | 行为与完成条件 |
|---|---|
| `yugfs volume list` | 区分受管镜像和已有 ReFS 卷。已登记但未挂载的卷仍可识别 |
| `yugfs volume info <volume-id>` | 返回镜像路径、实际挂载点、卷身份、文件系统、簇大小、块克隆能力、稀疏属性（`imageSparse`）及分离的三项空间指标（`volumeUsedBytes`、`imageLength`、`hostAllocatedBytes`）。未取得的值标未知 |
| `yugfs volume create D:\YuG-Workspaces --size 100GB [--auto-mount] [--sparse\|--no-sparse]` | 显式新建动态 VHDX（最小 50 GiB 且 512 字节扇区对齐，**默认启用稀疏属性**以支持读写挂载期由 OS 原生 TRIM 在线自动回收宿主空间；传 `--no-sparse` 可创建普通动态 VHDX）、通过 Operation Journal 分阶段追踪初始化/分区/格式化 ReFS/目录挂载与实时核验，成功后原子写入正式登记；可选配置开机自动挂载 |
| `yugfs volume mount <volume-id> [--home <路径>]` | 仅打开已登记且身份匹配的镜像，恢复目录挂载并复核。不得重新初始化、分区或格式化 |
| `yugfs volume recover [--dry-run] [--home <路径>] [ID]` | 扫描正式登记记录、未清理建卷操作日志与无日志受管布局挂载卷，执行实时对象身份核验，输出诊断与保守恢复结果 |
| `yugfs volume automount enable\|disable\|status <volume-id>` | 通过 Windows Task Scheduler 2.0 COM 原生接口管理 `\YuG-Agents-FS\Mount-<id>` 启动挂载任务（以 `NT AUTHORITY\SYSTEM` 运行，保留 `Authenticated Users` 只读状态查询） |

业务命令支持 [CLI JSON Schema v1 及稳定退出码](../../schemas/README.md)。不提供自动卸载、删除、自动压缩（Shrink/Compact）或调整容量命令。查询、预览、重挂和恢复都不能隐式触发新建或格式化流程。

## 2. 布局、稀疏 VHDX 在线回收与登记结构

### 2.1 稀疏动态 VHDX 与原生在线空间回收

新建受管卷默认启用 NTFS 稀疏文件属性（`--sparse`，可通过 `--no-sparse` 显式关闭）：

1. **创建与重新打开**：`Disk::create_with_sparse` 先通过原生 `CreateVirtualDisk` 创建空白动态 VHDX，核验文件身份 `Id` 后调用 `FSCTL_SET_SPARSE` 标记 `FILE_ATTRIBUTE_SPARSE_FILE`，随后使用 Windows SDK `virtdisk.h` 常量 `OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS`（`0x00000400`）重新打开并完成附加、GPT 初始化、ReFS 格式化与目录挂载。
2. **向后兼容已有普通动态 VHDX**：`Disk::open_once` 每次按镜像实际 `FILE_ATTRIBUTE_SPARSE_FILE` 属性决定打开标志——稀疏镜像传入 `OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS`，已有普通动态镜像保持 `OPEN_VIRTUAL_DISK_FLAG_NONE`，绝不擅自转换已有镜像；`volume mount`、开机自动挂载任务、`volume info/list`、`volume recover` 与 `doctor` 全链路统一走该逻辑。
3. **三项空间指标独立探测**：`native::image_info` 对稀疏文件优先通过 `GetFileInformationByHandleEx(..., FileCompressionInfo)`（回退 `GetCompressedFileSizeW`）读取宿主真实物理分配空间（`hostAllocatedBytes`），与镜像逻辑长度（`imageLength` = `EndOfFile`）及卷内使用量（`volumeUsedBytes` = `GetDiskFreeSpaceExW` 总量减余量）严格分离。
4. **无常驻服务**：释放空间依赖 Windows ReFS 与稀疏 VHDX 的操作系统原生在线 TRIM 回收机制，不引入后台守护进程，也不在每次删除工作空间后触发全卷 ReTrim；仍被其他工作空间引用的共享数据块绝不受影响。

```text
<宿主登记目录>（volume::registry()）
  <volume-id>.json                     正式受管卷登记记录（原子发布，不覆盖）
  journals\<operation-id>.json         建卷 Volume Operation Journal
  locks\.vol-create-<hash>.lock        按宿主目录路径归一化后的建卷互斥锁

D:\YuG-Workspaces\                     宿主 NTFS 目录示例
  storage.vhdx                         动态虚拟磁盘文件
  yugfs.volume\                        唯一受信的目录挂载入口
    Team\App\                          用户自行组织的主项目
    .yug\                              同卷集中管理根
      baselines\
      baseline-records\
      workspaces\
      records\
```

挂载点允许预先存在，但建卷前必须确认为空的本地目录；重挂时必须确认对象身份（`entry_id`）与登记一致。挂载点脱落后宿主目录仍可能存在，禁止向宿主目录直接写入，禁止隐式降级为普通复制，也不得把整个宿主目录纳入递归管理。

## 3. 创建流程、Operation Journal 状态机与建卷互斥锁

### 3.1 建卷互斥锁（`HostCreateLock`）

在执行任何建卷副作用或写模式 `volume recover` 之前，必须先获取宿主目录级互斥锁（`crates/core/src/volume/journal.rs`）：

- **锁文件位置**：`<registry>/locks/.vol-create-<sha256(normalized_host_root)[..16]>.lock`（路径统一反斜杠、去尾斜杠、转小写后再哈希，确保大小写变体互斥）。
- **锁机制**：基于 Windows `LockFileEx` 排他锁；同一宿主目录若已被并发建卷或恢复占用，`volume create` 立即返回 `TARGET_BUSY`（阶段 `lock`），`volume recover` 则标记 `in-progress` 并跳过。进程崩溃或异常终止时由操作系统内核自动释放锁句柄。

### 3.2 Volume Operation Journal 状态机

建卷编排（`volume::create_with_ops`）在产生**任何**磁盘副作用之前，先持久化初始意图日志 `<registry>/journals/<operationId>.json`；随后每完成一个真实阶段即原子推进并落盘（写入临时文件 `.jnl-<opId>.tmp` → `sync_all` → `NtSetInformationFile(FileRenameInformation)` 原子替换，绝不直接覆写原文件）：

```mermaid
stateDiagram-v2
    [*] --> creating : 获取 HostCreateLock + 宿主预检通过
    creating --> created : CreateVirtualDisk 成功（记录 imageId）
    created --> attached : AttachVirtualDisk + 读取 VirtualDiskId / diskNumber
    attached --> initialized : MSFT_Disk.Initialize(GPT)
    initialized --> partitioned : CreatePartition（记录 volumeGuid / partitionOffset / partitionLength）
    partitioned --> formatted : MSFT_Volume.Format(ReFS)
    formatted --> mounted : SetVolumeMountPointW 挂载到 yugfs.volume
    mounted --> validating : 全身份 + 区段 + ReFS 块克隆能力实时复核通过
    validating --> ready : 原子写入正式登记 volumeId.json 并清理日志
    ready --> [*]

    creating --> failed : 验证通过前任意阶段失败
    created --> failed : 验证通过前任意阶段失败
    attached --> failed : 验证通过前任意阶段失败
    initialized --> failed : 验证通过前任意阶段失败
    partitioned --> failed : 验证通过前任意阶段失败
    formatted --> failed : 验证通过前任意阶段失败
    mounted --> failed : 验证阶段失败
    validating --> recovery_required : 正式登记写入失败（passed_validation = true）
    recovery_required : recovery-required
```

各阶段与记录的关键字段如下：

| 阶段（`VolumeStage`） | 实现要点与落盘的身份锚点 | 拒绝条件 |
|---|---|---|
| `creating` | 核验管理员权限、容量 `>= 50 GiB` 且 512B 对齐、宿主为 NTFS 且通过宿主容量预检、`storage.vhdx` 不存在、`yugfs.volume` 为空目录；记录 `hostId`、`entryId` 并先落日志 | 宿主非 NTFS、宿主剩余不足、镜像已存在、入口非空、互斥锁被占 |
| `created` | `CreateVirtualDisk` 创建动态 VHDX；记录 `imageId` | 无法创建独占镜像或来源不明 |
| `attached` | `AttachVirtualDisk`（不自动分配盘符、进程退出后保持附加）；获取 `VirtualDiskId` 并复核 `imageId` 未变；等待枚举物理盘号（`diskNumber` 仅作临时辅助信息，绝不作为恢复唯一归属依据） | 镜像被替换、附加失败或设备枚举超时 |
| `initialized` | 按已持有虚拟磁盘句柄交叉校验 `VirtualDiskId`、总线类型、容量、RAW 与零分区后调用 `MSFT_Disk.Initialize` 建 GPT | 禁止按盘号、列表顺序或容量单独选择磁盘 |
| `partitioned` | 复核 GPT 及归属后 `CreatePartition` 新建数据分区，记录 `volumeGuid`、`partitionOffset` 与 `partitionLength` | 映射不唯一、发现非预期分区或无法证明为本次新建空卷 |
| `formatted` | 核验区段归属后 `MSFT_Volume.Format` 格式化为 ReFS | 卷已被替换或区段漂移 |
| `mounted` | 挂载前再次复核区段与入口为空，调用 `SetVolumeMountPointW` 绑定到 `yugfs.volume` | 入口非空或区段变化 |
| `validating` | 全面复核 `hostId`、`imageId`、`entryId`、`VirtualDiskId`、挂载点 `volumeGuid`、挂载后区段及 `describe_volume().can_clone()` | 任一身份漂移、挂载指向他卷或不支持 ReFS 块克隆 |
| `ready` | 原子发布正式登记 `<volumeId>.json`（不覆盖已有文件），更新日志为 `ready` 后安全删除该操作日志；若指定 `--auto-mount` 再注册启动计划任务 | 登记文件写入失败则不报成功 |
| `failed` | 验证阶段通过前任意失败，回写 `lastError` 与 `recoveryHint` 并保留日志供 `volume recover` 核查（模拟硬崩溃 `INJECTED_CRASH` 时保留崩溃前最后已落盘日志原样） | — |
| `recovery-required` | 建卷已通过完整实时验证（`passed_validation() == true`），但写入正式登记 `<volumeId>.json` 失败；保留完整身份日志，解除故障后运行 `volume recover` 可幂等补齐登记 | — |

重挂（`volume mount`）仅打开已登记且身份匹配的镜像，逐项复核 `hostId`、`imageId`、`entryId`、`VirtualDiskId`、挂载点与 ReFS 块克隆能力，绝不进入初始化、分区或格式化分支。

## 4. `volume recover` 实时身份核验判定矩阵与安全边界

`volume recover`（`crates/core/src/volume/recovery.rs`）依次扫描三类对象：(1) 正式登记记录 `<reg>/<volumeId>.json`；(2) 未清理建卷操作日志 `<reg>/journals/*.json`；(3) 无登记且无操作日志但路径末级为 `yugfs.volume` 的本机 ReFS 挂载卷。

### 4.1 实时身份交叉核验链

恢复流程**绝不仅凭操作日志记录的阶段字段推断磁盘状态**，而是实时探查并交叉核验全部对象身份：

1. 宿主目录对象身份 `host_id`（`Chain::plain` 无链接穿透）
2. VHDX 镜像文件身份 `image_id`（二次复核防 TOCTOU）
3. 挂载入口目录身份 `entry_id`
4. 虚拟磁盘元数据 `VirtualDiskId`（通过只读打开 VHD 句柄读取）
5. 附加磁盘总线类型 `BusType == 15`（`Virtual`，严禁操作任何物理磁盘）
6. 磁盘分区表类型 `PartitionStyle == 2`（`GPT`）
7. 挂载入口实际指向的 `Volume GUID`
8. 卷磁盘区段 `VOLUME_DISK_EXTENTS`（`(partition_offset, partition_length)` 精确匹配）与目标卷的 ReFS 块克隆能力 `can_clone()`

### 4.2 判定矩阵（11 类 `VolumeRecoveryKind`）

| 分类（`kind`） | 典型现场与实时核验结论 | 默认 `action`（`--dry-run` / 实执行） | 处理策略 |
|---|---|---|---|
| `healthy` | 正式登记存在且全部实时身份核验一致 | `skipped` | 无需恢复；普通用户运行时会附告警提示底层 VHD 句柄与区段校验需管理员权限 |
| `in-progress` | 宿主目录 `HostCreateLock` 处于活跃状态 | `skipped` | 建卷正在进行中，严禁干扰 |
| `incomplete-before-vhdx` | 日志记录未生成 VHDX，实时确认 `storage.vhdx` 不存在、入口未挂载且无用户数据 | `would_recover` / `recovered` | **允许自动恢复**：仅安全删除该过期操作日志，不删除任何目录 |
| `mounted-unregistered`（可补登记） | (a) 健康正式登记已存在且与日志全部身份匹配；或 (b) 卷已挂载未登记、未违反用户数据保护，且日志记录了完整身份基线并全部通过实时 8 项核验（含 ReFS 块克隆能力） | `would_recover` / `recovered`（登记写入失败则为 `failed`） | **允许自动恢复**：(a) 仅清理残留日志；(b) 幂等原子补写正式登记 `<volumeId>.json` 后清理日志 |
| `mounted-unregistered`（不可补登记） | 已挂载但缺少完整日志身份基线、非管理员无法打开 VHD 句柄、或卷不支持 ReFS 块克隆 | `manual_required` | 拒绝盲目自动登记，保留现场并给出手工排查建议 |
| `unregistered-vhdx` | `storage.vhdx` 已存在但未附加、未挂载（如 `created` 阶段中断或重启后残留） | `manual_required` | 绝不自动删除 VHDX，要求人工核实后手工清理再重建 |
| `attached-unmounted-disk` | 虚拟磁盘处于已附加但未挂载状态（如 `attached`/`initialized`/`partitioned`/`formatted` 中断） | `manual_required` | 输出实时盘号、分区表与文件系统摘要，绝不自动分离、分区或格式化 |
| `unregistered-volume` | 发现无正式登记且无操作日志的空 `yugfs.volume` 挂载卷 | `manual_required` | 缺少对象身份基线，禁止自动登记或清理 |
| `unregistered-with-user-data` | 挂载点（或未挂载目录）内存在非系统用户文件（排除 `System Volume Information` 与 `$RECYCLE.BIN`），且属于无日志孤儿卷、未通过建卷校验的未登记卷或未挂载残留 | `manual_required` | **最高优先级保护**：严禁自动登记、删除、格式化、分区或卸载 |
| `corrupted-record` | 正式登记 JSON 损坏、格式版本不符或路径/ID 校验失败 | `manual_required` | 保留损坏的登记文件及关联日志，拒绝自动覆盖或删除 |
| `corrupted-journal` | 操作日志 JSON 损坏或 schema 校验失败 | `manual_required` | 保留损坏的操作日志，提示人工核查宿主目录与附加磁盘 |
| `identity-mismatch` | 宿主/镜像/入口/VirtualDiskId/Volume GUID/区段/BusType/PartitionStyle 任一核验冲突，或日志与已有正式登记冲突 | `manual_required` | 立即中止并保留现场，严禁覆盖登记、删除镜像或卸载 |

### 4.3 保守安全边界（硬性禁止项）

- **禁止自动删除 `storage.vhdx`**：无论日志停留在任何阶段，只要 VHDX 镜像文件已落盘，`volume recover` 绝不自动删除镜像文件。
- **禁止重新初始化、重新分区或重新格式化**：恢复路径不调用任何磁盘写结构 API（`Initialize` / `CreatePartition` / `Format`）。
- **禁止强制卸载或自动分离磁盘**：特别是含用户数据或身份冲突的卷，绝不执行隐式卸载或分离。
- **禁止删除损坏记录或日志**：`corrupted-record` 与 `corrupted-journal` 一律原样保留，防止掩盖故障现场或破坏审计线索。

## 5. 双侧容量管理与预检模型

动态 VHDX 的典型运维陷阱在于“卷内有余量、宿主已写满”：即使 ReFS 卷内 `freeBytes` 仍显示剩余上百 GiB，只要底层宿主 NTFS 分区剩余空间不足，动态 VHDX 扩容写入仍会触发 `DISK_FULL` 甚至卷脱机；此外，在 ReFS 卷内删除大量工作空间或旧基线后，动态 VHDX 的宿主分配空间不会自动收缩。

为此，`crates/core/src/volume/capacity.rs` 建立了统一的双侧容量评估与膨胀检测模型（`CapacitySnapshot` → `evaluate_capacity` → `CapacityReport`），同时输出 `volumeFreeBytes`、`volumeUsedBytes`、`hostFreeBytes`、`virtualBytes`、`imageLength`、`hostAllocatedBytes`、`reclaimableEstimateBytes`、`bloatRatio`、`vhdxBloated` 与分级风险 `CapacityRisk`（`ok` / `warning` / `blocked`）。

### 5.1 阈值与判定规则

| 检查维度 | 告警阈值（`CapacityRisk::Warning`） | 硬阻断阈值（`CapacityRisk::Blocked`） | 问题码（`CapacityIssue.code`） |
|---|---|---|---|
| **ReFS / 目标卷剩余空间** | `volume_free - required_bytes < 5 GiB`（`VOLUME_FREE_WARN_BYTES`） | `volume_free < 512 MiB` 或 `required_bytes > 0 && volume_free < required_bytes + 512 MiB`（`VOLUME_FREE_BLOCK_BYTES`） | `VOLUME_SPACE_LOW` / `VOLUME_SPACE_INSUFFICIENT` |
| **宿主 NTFS 剩余空间**（受管动态 VHDX 与建卷宿主） | `host_free - required_bytes < 10 GiB`（`HOST_FREE_WARN_BYTES`） | `host_free < 1 GiB` 或 `required_bytes > 0 && host_free < required_bytes + 1 GiB`（`HOST_FREE_BLOCK_BYTES`） | `HOST_SPACE_LOW` / `HOST_SPACE_INSUFFICIENT` |
| **宿主剩余空间未知** | 受管卷无法获取 `host_free_bytes` 时发出警告 | `volume create` 建卷前（`evaluate_host_for_create`）升级为硬阻断 | `HOST_SPACE_UNKNOWN` |
| **动态 VHDX 膨胀检测** | 同时满足：`host_allocated >= 4 GiB`（`BLOAT_MIN_ALLOC_BYTES`）、`host_allocated > 2 * volume_used` 且 `reclaimable_estimate >= 2 GiB`（`BLOAT_MIN_DELTA_BYTES`） | 仅告警不阻断，提示空闲安全卸载后手动执行 `Optimize-VHD` | `VHDX_BLOAT` |

当出现“ReFS 卷内仍有富余但宿主 NTFS 触发告警/硬阻断”时，错误与告警消息会显式同时指出卷内剩余与宿主瓶颈，避免用户误判。

### 5.2 全链路接入点

| 调用入口 | 调用函数 | `required_bytes` 口径 | 行为 |
|---|---|---|---|
| `yugfs volume create` | `evaluate_host_for_create` | `0`（要求宿主 `>= 1 GiB` 底线且可读） | 触发 `Blocked` 时返回 `DISK_FULL`（`stage = "preflight"`）并附带 `CapacityReport` |
| `yugfs doctor` | `check_volume_capacity`（当前目录）+ `evaluate_managed_volume_capacity`（全部受管卷） | `0` | 只读诊断：汇总卷内空间、宿主 NTFS 空间、VHDX 膨胀比与未清理建卷日志提示 |
| `yugfs workspace create` | `preflight_volume_capacity` → `check_volume_capacity` / `enforce_volume_capacity` | 全部计划传输项的 `planned.written_bytes` 之和 | `--dry-run` 只读输出告警；实执行触发 `Blocked` 时阻断并返回 `DISK_FULL` + `CapacityReport` |
| `yugfs baseline create` | `preflight_volume_capacity` → `check_volume_capacity` / `enforce_volume_capacity` | 全部计划捕获项的 `planned.written_bytes` 之和 | 同上，防止捕获大基线前把宿主或卷写满 |
| `yugfs baseline apply` | `preflight_volume_capacity` → `check_volume_capacity` / `enforce_volume_capacity` | 全部计划应用项的 `planned.written_bytes` 之和 | 同上，保证外部 Worktree 接入前双侧空间满足底线 |

## 6. 两个必须保留的回归场景

1. **重新打开镜像**：在[失败批次](../../benchmarks/results/volume-225514-3d5b93/native.log)中，准备前记录的 Identifier 与重开值不一致；[最终批次](../../benchmarks/results/volume-225728-8c12d8/native.log)中 `VirtualDiskId` 跨进程及重挂保持一致。相同虚拟磁盘 ID 仍需结合实际卷 GUID、磁盘区段及路径对象身份联合校验。
2. **不能直接分离**：[反例](../../benchmarks/results/volume-225554-a34c0d/native.log)在直接分离重挂后读到零值。确需分离时，必须先确认归属，按刷新卷 → 锁卷 → 卸载文件系统 → 移除挂载点 → 释放句柄的顺序执行，再分离；任何必要步骤失败时立即停止并保留现场，不得在析构、超时或异常退出时强制分离。

## 7. 验收与局限

- 核心逻辑通过 `VolumeOps` 抽象（`crates/core/src/volume/ops.rs`）与 `crates/core/tests/volume_recovery.rs` 在 NTFS 上对全部 11 阶段建卷日志、硬崩溃、并发建卷锁、全部 11 类 `VolumeRecoveryKind` 判定、身份冲突与双侧容量/VHDX 膨胀执行自动化回归（Tier 1）。
- 真实动态 VHDX 创建、挂载、重启后重挂及 ReFS 块克隆测试保留为 `#[ignore]` 的 Tier 2 硬件验证套件，不以 mock 替代真实磁盘链路验证。
- 开机自动挂载通过 Windows Task Scheduler 2.0 COM 注册启动任务，需要管理员权限启用/禁用，普通用户仅支持只读 `status` 查询。
- 真实断电测试、跨 Windows 版本矩阵与自动 VHDX 压缩不在当前交付范围内。
