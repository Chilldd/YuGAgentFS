# YuGFS 统计与可观测性设计

> 状态：已落地实现  
> 更新日期：2026-12-25  
> 配套文档：[statistics-and-performance.md](statistics-and-performance.md)、[architecture.md](architecture.md)、[volume-manager.md](volume-manager.md)、[workspace-lifecycle.md](workspace-lifecycle.md)

## 1. 背景与目标

YuGFS 的核心价值是通过 ReFS COW 减少多个并行工作空间的重复物理存储，并在保持文件隔离、兼容性与数据安全的前提下复用已有构建产物。当前已具备单次操作统计（`OperationStats`）、按需物理簇分析（`DeepClusterStats`）、工作卷容量检测和性能实验数据，但尚缺少统一的历史记录与版本对比能力。

本模块回答以下核心问题：

1. YuGFS 实际使用了多少次，有多少个工作空间，各项目使用情况如何？
2. 实际执行了多少块克隆和数据复制？当前共享物理簇占用是多少？
3. 工作卷与宿主 VHDX 实际占用如何变化？
4. 创建、继承、删除、快照、基线及恢复操作耗时如何，失败主要发生在哪里？
5. 新版本相较旧版本有哪些改善或退化？对比数据是否具有可比性？

### 1.1 设计原则

- **复用优先**：复用现有 `OperationStats`、`Counts`、`StageTimings`、`DeepClusterStats` 与 Volume Capacity 能力，避免重复实现存储统计。
- **本地零侵入**：本地 SQLite 单文件持久化、无网络上传、无常驻服务，不影响外部构建工具的行为。
- **低开销**：普通操作仅记录已有计数与总耗时；不额外遍历工作树、不计算全量文件哈希、不执行额外 Git 状态扫描或自动深度物理簇分析。
- **故障隔离**：统计数据库不是业务真相源，不参与工作空间 Ready 判定、文件所有权校验或异常恢复。统计初始化或写入失败不得改变业务返回值、退出码或污染 JSON stdout。
- **口径诚实**：历史事件、当前状态、容量采样与基准实验分别建模，绝不混淆累计块克隆与真实磁盘净节省。
- **契约兼容**：CLI 与 Rust Library 共用核心统计逻辑，完全保留现有 `stats`、`workspace stats` 和全部业务命令的 JSON 契约与公开 API 签名。

### 1.2 非目标

本阶段不开发独立 GUI、远程监控服务、自动构建跟踪器或专用编译缓存系统；不修改 Cargo、`sccache`、`huacnlee/cargo`、.NET、npm 等外部工具配置及缓存；不推断未观测到的构建加速时间；不承担 Workspace、Volume 或 Snapshot 的事务日志职责。

## 2. 现有实现与演进方式

| 现有模块 | 当前能力 | 本次扩展 |
| --- | --- | --- |
| `crates/core/src/stats/mod.rs` | `OperationStats`、`StageTimings`、`DeepClusterStats`、`GlobalStats` | 复用既有模型，新增构建身份、SQLite 持久化、采集器、采样、聚合与版本对比 |
| `crates/core/src/stats/deep.rs` | 按需查询物理簇与共享关系 | 扩展 `fileCount`/`failedCount`/`skippedLinks`/`measurementComplete`（均 `#[serde(default)]`）并支持显式快照保存 |
| `workspace/derive.rs` & `derive/apply.rs` | 已产出完整 `OperationStats` 与 `StageTimings` | 在根操作终态直接上报完整计数与分阶段耗时 |
| `workspace`（legacy/remove/recover）、`snapshot`、`baseline`、`storage`、`volume` | 尚无统一 `OperationStats` / `StageTimings` | 在操作边界轻量补充总耗时、已知字节计数与错误码，未测量分阶段保持 `NULL` |
| `crates/cli/src/main.rs` 的 `stats` | 聚合当前现存工作空间 `stats_summary` 与当前卷容量 | 保留旧 `yugfs stats [--repo] [--all] [--deep]` 契约不变，扩展 `stats <subcommand>` 与 `--version` |

> 说明：现有 `GlobalStats.totalClonedBytes`、`totalWrittenBytes`、`totalWorkspaceLogicalBytes` 来自当前仍保留的工作空间记录，删除工作空间可能使其减少。本次保持旧字段语义不变，所有历史累计与时间序列查询均通过新子命令提供。

## 3. 总体架构

```mermaid
flowchart TD
    W[Workspace / External Apply] --> C[Operation Collector]
    S[Storage / Snapshot / Baseline] --> C
    V[Volume / Recovery] --> C
    B[Build Identity] --> C
    C --> R[SQLite Local Store]
    P[显式容量采样 / 深度物理簇采样] --> R
    R --> A[Query & Compare Engine]
    A --> CLI[CLI / JSON v1]
    A --> API[Rust Library]
```

模块组织位于 `crates/core/src/stats/`：

```text
crates/core/src/stats/
  mod.rs          # 现有统计模型、公开导出与模块入口
  deep.rs         # 现有物理簇分析（扩展结构化完整度字段）
  event.rs        # BuildIdentity、事件/采样/查询/对比数据模型
  store.rs        # SQLite（rusqlite bundled）持久化、安全预检与 schema 迁移
  collector.rs    # 线程局部嵌套抑制、终态单次记录与 CLI/Core operationId 关联
  sample.rs       # 显式容量采样与深度物理簇采样持久化
  query.rs        # 时间范围、项目、版本、容量聚合、导出与裁剪
  compare.rs      # 版本对比、nearest-rank 分位数与可比性判定
```

## 4. 统计指标与口径

### 4.1 使用与可靠性

| 指标 | 含义与计算方式 |
| --- | --- |
| `operationsTotal` | 统计范围内已记录的终态操作总数 |
| `operationsSucceeded` / `operationsFailed` / `operationsCancelled` | 按终态分类，取消（`CANCELLED`）单独统计 |
| `successRate` | `succeeded / (succeeded + failed)`，明确排除取消操作；分母为 0 时返回 `null` 并同时返回分母 `successRateDenominator` |
| `workspaceCreatedCount` / `workspaceRemovedCount` | 成功创建（含 `workspace.create`/`workspace.derive`）/ 删除的受管工作空间数量 |
| `externalApplyCount` | 成功的 External Apply（`workspace.apply`）次数，不计入受管工作空间创建数 |
| `recoverOperationCount` / `recoveredItemCount` | 恢复操作执行次数 / 实际恢复条目数，不混同 |
| `errorsByCode` | 按稳定错误码（`Error.code`）与操作阶段（`Error.stage`）分组，不解析中文文案 |

> 强杀与未完成边界：为保证 10 进程并发下的低写开销，统计库采用**终态单次写入**，不在操作开始时预写 `started` 记录。进程被强杀留下的业务残局由现有 `RecordState` 和 `volume/journal.rs` 负责识别与恢复，并在统计库中通过后续 `*.recover` 事件可见。

### 4.2 存储复用

| 指标 | 含义 |
| --- | --- |
| `historicalClonedBytes` | 统计期间成功操作报告的块克隆字节累计，**不等同于永久磁盘净节省** |
| `historicalWrittenBytes` | Storage Engine 报告的实际复制写入量，不含外部 Git/构建过程的磁盘 IO |
| `partialTransferBytes` | 失败或取消操作中已知的部分传输量，与成功操作分开汇总 |
| `cloneUtilization` | `clonedBytes / (clonedBytes + writtenBytes)`，分母为 0 时为 `null`；仅描述传输方式占比 |
| `logicalBytes` | 深度扫描范围内文件逻辑大小 |
| `uniquePhysicalClusterBytes` / `sharedPhysicalClusterBytes` / `dedupedTotalPhysicalBytes` | 按卷去重后的独享、共享与总物理数据簇字节 |
| `unallocatedOrDelayedBytes` | 稀疏空洞与延迟分配（`LCN < 0`）字节 |
| `sharedPhysicalRatio` | `sharedPhysicalClusterBytes / dedupedTotalPhysicalBytes`，分母为 0 时为 `null` |

`logicalBytes - dedupedTotalPhysicalBytes` 不标记为 YuGFS 净节省量；不同项目可能共享物理簇，不能将单项目去重值相加作为全局物理占用。

### 4.3 性能与分位数

按 `operationKind`、`requestedMode`、`actualMode`、`version`、`projectId` 等维度聚合：

- 样本数、均值、最小值、最大值、P50、P95、P99（采用明确的 nearest-rank 算法：升序排列后取第 `ceil(p * n)` 项，1-indexed；`n = 0` 返回 `null`；`n < 20` 附带样本不足提示）。
- 总耗时及可选分阶段耗时（`scanMs`、`gitMs`、`storageMs`、`verifyMs`）；未测量阶段为 `null`，不填 `0`。
- 成功操作与失败/取消操作耗时分别统计；版本对比默认仅对成功操作计算耗时分位数，失败率单独对比。
- 使用单调时钟 `Instant` 测量耗时，UTC 毫秒时间戳（`SystemTime`）记录事件发生时间。

### 4.4 容量采样

复用 `volume::check_volume_capacity` 与 `volume::list` 能力采集：

- 卷内已用/剩余容量、虚拟容量、VHDX 逻辑长度 `imageLength`、宿主真实分配量 `hostAllocatedBytes`、宿主卷剩余容量 `hostFreeBytes`、镜像稀疏属性 `imageSparse` 与受管卷标识。
- 镜像重建或替换通过 `imageGeneration`（复用受管卷 `virtualDiskId` 或稳定标识）分段，物理 Dev Drive 的 VHDX 专属字段返回 `null`。
- 同一镜像两次采样间的 `hostAllocatedBytes` 下降仅表述为“观察到的宿主占用变化”，不自动归因于单次工作空间删除；不同 VHDX 位于同一宿主盘时不得叠加 `hostFreeBytes`。

## 5. 软件版本与构建身份

### 5.1 版本体系

在根 `Cargo.toml` 新增 `[workspace.package]` 定义 `version = "0.1.0"`，`crates/core` 与 `crates/cli` 通过 `version.workspace = true` 继承，避免版本号漂移。

### 5.2 BuildIdentity

| 字段 | 来源与约束 |
| --- | --- |
| `version` | `CARGO_PKG_VERSION` |
| `gitCommit` | 优先读取 CI 环境变量 `YUGFS_GIT_COMMIT`，其次在 `build.rs` 读取 `.git/HEAD` 及其指向 ref（含 worktree `commondir` 与 `packed-refs`） |
| `gitDirty` | 优先读取 `YUGFS_GIT_DIRTY`（`true`/`false`），否则在 `build.rs` 中以 `GIT_OPTIONAL_LOCKS=0 git status --porcelain=v1` 自动检测工作树脏状态 |
| `sourceFingerprint` | `build.rs` 对工作区 `Cargo.toml`、`Cargo.lock` 与 `crates/{core,cli}/src/**/*.rs` 计算确定性 SHA-256 源码指纹（16 位十六进制），通过 `cargo:rerun-if-changed` 仅在源码变更时重算 |
| `buildProfile` | 编译期 `debug` / `release`（`PROFILE`） |
| `targetTriple` | 编译期目标平台（`TARGET`） |
| `buildId` | 优先读取 `YUGFS_BUILD_ID`，否则按 `(version, gitCommit, gitDirty, sourceFingerprint, buildProfile, targetTriple, features)` 生成确定性短标识，确保同一 Git Commit 下不同源码修改产物可唯一区分 |
| `statsSchemaVersion` | 统计数据库 schema 版本（当前为 `3`） |

CLI 提供 `yugfs --version` 与 `yugfs --version --json`（纳入 `yugfs-cli-v1.schema.json`）；查询子命令中的版本筛选统一使用 `--app-version` 避免参数冲突。

## 6. 持久化与数据模型

### 6.1 存储选型与路径安全

- 采用 **SQLite（`rusqlite` + `bundled` 特性）**，单二进制自包含，无需目标机器安装 `sqlite3.dll`。
- 默认路径：`<YUGFS_HOME>/stats/observability.sqlite3`；未设置 `YUGFS_HOME` 时使用 `%LOCALAPPDATA%\YuG-Agents-FS\stats\observability.sqlite3`，与现有 `volume::registry()` 保持完全一致，确保测试环境通过 `YUGFS_HOME` 彻底隔离。
- 环境变量开关：`YUGFS_STATS=off|0|false` 时彻底禁用统计，不创建 `stats` 目录、不打开或初始化数据库。
- 安全边界：
  - 打开数据库前复用 `local()` 与 `Chain::plain()` 校验父目录与目标文件均非重解析点（符号链接/Junction）。
  - 拒绝在 UNC 网络共享路径上初始化或启用 WAL。
  - 说明：由于 SQLite 通过路径打开文件而非 Win32 相对父句柄，防重解析点为打开前校验（存在极小 TOCTOU 窗口），且统计库本身不承载任何业务安全判定。

### 6.2 数据库 Schema（`PRAGMA user_version = 3`）

| 表 | 关键字段 |
| --- | --- |
| `builds` | `build_id` PK, `version`, `git_commit`, `git_dirty`, `source_fingerprint`, `build_profile`, `target_triple`, `stats_schema_version`, `first_seen_utc_ms` |
| `projects` | `project_id` PK, `display_name`（可空）, `first_seen_utc_ms`, `last_seen_utc_ms` |
| `operation_events` | `operation_id` PK, `build_id`, `project_id`, `workspace_id`, `volume_id`, `kind`, `started_at_utc_ms`, `finished_at_utc_ms`, `status`, `duration_ms`, `requested_mode`, `actual_mode`, `clone_supported`, `clone_verified`, `scanned_files`, `logical_bytes`, `cloned_bytes`, `written_bytes`, `partial_bytes`, `recovered_items`, `counts_json`, `timings_json`, `error_code`, `error_stage`, `runtime_env`, `data_complete`, `event_schema_version` |
| `volume_samples` | `sample_id` PK, `volume_id`, `image_generation`, `build_id`, `operation_id`, `sampled_at_utc_ms`, `managed`, `is_physical_dev_drive`, `virtual_bytes`, `volume_used_bytes`, `volume_free_bytes`, `image_length`, `host_allocated_bytes`, `host_free_bytes`, `image_sparse`, `sample_status`, `trigger` |
| `deep_samples` | `sample_id` PK, `scope_kind`, `scope_id`, `project_id`, `workspace_id`, `volume_id`, `scope_definition`, `sampled_at_utc_ms`, `build_id`, `logical_bytes`, `deduped_physical_bytes`, `shared_physical_bytes`, `unique_physical_bytes`, `unallocated_bytes`, `file_count`, `failed_count`, `skipped_links`, `measurement_complete`, `probe_ms`, `caveats_json` |

补充约定：

- `project_id` 对已知项目使用稳定标识（`proj-` + `sha256(project_key)[..16]`；`YUGFS_STATS_HIDE_PROJECT_NAME=1` 时不落库 `display_name`），默认不保存逐文件路径、完整命令行、环境变量、凭据或异常堆栈，不入库 `ReasonCount.sample_paths`。
- 所有 `u64` 写 SQLite 前经受控转换（超 `i64::MAX` 记为 `NULL` 并标记 `data_complete = 0`），聚合时使用 `i128` 防止溢出。
- **并发与初始化安全**：
  - 首次建库、切换 `WAL` 与 Schema 迁移（`0 -> 3`、`1 -> 2 -> 3`）由跨进程文件锁 `<YUGFS_HOME>/stats/.stats-init.lock` 串行化，彻底消除多进程冷启动 WAL 锁升级竞态；常态（已处于 WAL 且为最新 Schema）走无锁快速路径，零额外文件锁开销。
  - 写连接启用 `PRAGMA journal_mode = WAL`、`PRAGMA synchronous = NORMAL`、`PRAGMA busy_timeout = 3000`，并对瞬态 `SQLITE_BUSY` / `SQLITE_LOCKED` / `SQLITE_PROTOCOL` 执行有界抖动退避重试（总上限 5s）。
- **持久化写入失败诊断**：所有统计写入失败除记录进程内计数外，同时追加写入独立于 SQLite 的 `<YUGFS_HOME>/stats/diagnostics.jsonl`（受体积上限与防符号链接校验约束），CLI 进程退出后仍可通过 `yugfs stats status` 追踪 `persistedWriteFailures` 与 `recentDiagnostics`。
- **持久化状态诚实上报**：`workspace settle` 与 `stats sample` 统一返回 `persisted` 与四态 `persistenceStatus`（`persisted` / `partial` / `failed` / `disabled`），仅在全部目标记录实际提交成功后才返回 `persisted = true`。
- **作用域隔离与共享卷不归属单项目**：`stats summary` 统一按时间范围、项目、工作空间与工作卷过滤操作、容量及深度采样；当多个项目共享同一工作卷时，项目视图下返回 `capacityScope: "shared-volume-unattributed"`，绝不将整卷容量及变化归属于单个项目。
- **多维度版本对比可比性**：`stats compare` 综合样本量、文件数/逻辑字节数工作量漂移（`>= 2x` 判为 `incomparable`）、存储模式与块克隆能力（ReFS/NTFS）、构建 profile、目标架构、运行环境（`runtimeEnv`）、工作卷及 `gitDirty` 状态输出 `comparable` / `partial` / `incomparable` / `insufficient`。
- `PRAGMA user_version > 3` 时拒绝写入并在诊断状态标注“数据库版本高于当前二进制”，绝不降级覆盖；旧版 v1/v2 库在纯只读查询下保持兼容、首次写入自动幂等升级；数据库文件损坏时不自动删除重建，保持核心业务正常执行。

## 7. 事件采集与生命周期

### 7.1 采集边界与嵌套抑制

- 在 Core 根操作边界统一采集（覆盖 CLI 与 Rust Library 直接调用）：
  - `workspace.create`、`workspace.derive`、`workspace.apply`、`workspace.settle`、`workspace.remove`、`workspace.recover`
  - `snapshot.create`、`snapshot.restore`、`snapshot.remove`、`snapshot.prune`、`snapshot.recover`
  - `baseline.create`、`baseline.apply`、`baseline.remove`、`baseline.prune`、`baseline.recover`
  - `clone`（仅独立 `Request::run()`，排除 `plan()` 与内部嵌套调用）
  - `volume.create`、`volume.mount`、`volume.recover`
- **嵌套抑制**：通过线程局部作用域深度（`StatsScope`）实现——外层业务操作进入时深度 `0 -> 1`，内部调用 `engine.clone_path(...).run()` 检测到深度 `> 0` 时自动跳过独立记账，仅由根操作汇总一次事件，无需改动任何公开 API 签名。
- **`operationId` 统一**：根操作启动时若外层 CLI 已注入 `operationId` 则复用，否则自动生成并回传给 CLI JSON envelope，确保即使失败场景下 JSON 中的 `operationId` 也与数据库一致。
- **零副作用原则**：查询命令、`--version`、`--help`、所有 `--dry-run` 与 `plan_*` 均不写统计库、不建目录。

### 7.2 采样策略

- 默认主路径（`derive_workspace` / `workspace remove` 等）不新增昂贵卷容量探测，保持核心路径低延迟。
- 显式采样通过 `yugfs stats sample [--repo <path>] [--all] [--deep]` 持久化 `volume_samples` 与可选 `deep_samples`。
- 原有 `yugfs stats [--repo <path>] [--all] [--deep]` 保持纯只读行为，不写入历史库。

## 8. CLI 与 JSON 契约

完全保留 `yugfs stats [--repo <path>] [--all] [--deep]` 与 `yugfs workspace stats <target>` 的既有行为和 JSON 结构。新增收敛后的命令面：

| 命令 | JSON `command` 值 | 用途 |
| --- | --- | --- |
| `yugfs --version [--json]` | `version` | 输出二进制 `BuildIdentity` |
| `yugfs stats summary [--days N \| --today] [--from <ms/date>] [--to <ms/date>] [--repo <path>] [--workspace <id>] [--volume <id>] [--app-version <ver>] [--operation <kind>] [--group-by project\|version]` | `stats summary` | 历史总览（统一项目/工作空间/工作卷/时间过滤，支持分组聚合） |
| `yugfs stats history [--limit N] [--offset N] [--operation <kind>] [--app-version <ver>] [--repo <path>] [--workspace <id>] [--volume <id>] [--days N]` | `stats history` | 分页查询事件明细（默认 50，最大 1000） |
| `yugfs stats versions [--days N]` | `stats versions` | 列出历史版本、commit、buildProfile 与样本量 |
| `yugfs stats compare <before> <after> [--operation <kind>] [--repo <path>] [--mode <mode>] [--profile <profile>] [--from-commit <sha>] [--to-commit <sha>] [--days N]` | `stats compare` | 版本性能与可靠性对比及工作量/模式/环境多维可比性说明 |
| `yugfs stats capacity [--days N] [--volume <id>]` | `stats capacity` | 卷与 VHDX 宿主容量历史采样序列（标注多项目共享卷） |
| `yugfs stats sample [--repo <path>] [--all] [--deep]` | `stats sample` | 显式采集并持久化容量或深度物理簇样本（回报 `persistenceStatus`） |
| `yugfs stats export [--days N] [--format jsonl\|json]` | 专用导出流（与 `--json` 互斥） | 流式导出本地统计历史 |
| `yugfs stats status` | `stats status` | 查看统计库路径、schema 版本、记录数、持久化写入失败诊断及当前构建身份 |
| `yugfs stats prune --before <date> (--dry-run \| --yes)` | `stats prune` | 预览或裁剪历史统计数据（不影响任何工作空间/卷/快照） |
| `yugfs workspace settle [--worktree <path>] [--deep]` | `workspace settle` | 外部 Worktree 销毁/结算前采样与落盘（如实回报 `persisted` 与 `persistenceStatus`） |

所有新查询命令（除专用流式 `stats export` 外）均遵守 `schemas/yugfs-cli-v1.schema.json` 统一 envelope 契约，并纳入 `crates/cli/tests/contract.rs` 校验。

## 9. 验收标准

1. **事件准确与嵌套防重**：成功/失败/取消事件准确入库；`workspace create/derive`、`snapshot create`、`baseline create` 内部调用 `clone_path` 不产生重复 `clone` 事件；CLI JSON `operationId` 与数据库一致。
2. **历史持久化与版本隔离**：删除工作空间后历史仍可读；不同 `version`/`gitCommit`/`buildProfile` 可独立分组与对比。
3. **dry-run 与开关隔离**：`--dry-run` 与 `YUGFS_STATS=off` 不创建统计目录或数据库文件。
4. **多进程并发与故障降级**：10 并发进程同时执行业务操作无崩溃、不阻断业务；数据库损坏、只读目录、未来 schema 版本下核心业务返回值与退出码不受影响。
5. **契约与兼容性**：既有 CLI 测试、Core 单元测试、JSON Schema 契约测试、fault-injection 检查与 Release 构建全部通过。
