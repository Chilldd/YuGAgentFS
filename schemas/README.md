# YuGAgentFS CLI JSON Schema 契约（v1）

本目录维护 `yugfs --json` 对外机器消费契约的正式 JSON Schema 定义：

- [yugfs-cli-v1.schema.json](./yugfs-cli-v1.schema.json)（JSON Schema Draft 2020-12）

## 1. 版本与兼容性规则

1. **主版本不可破坏**：`schemaVersion: 1` 生命周期内，不删除既有必填字段、不修改既有字段类型或语义、不改变既有枚举值含义、不改变既有退出码映射。
2. **向后兼容演进**：在 v1 内仅允许新增**可选字段**、新增子命令、新增错误码或新增可选状态枚举；涉及破坏性变更时必须发布新主版本（如 `yugfs-cli-v2.schema.json` 并递增 `schemaVersion`）。
3. **禁止解析展示文案**：消费端（如 Agent、编排器、CI 脚本）必须只依据 `schemaVersion`、`success`、`status`、`command`、`data` 结构化字段、`error.code`、`error.stage`、`error.osCode` 及进程退出码做分支判定，**禁止正则匹配或字符串解析中文 `message`、`warnings`、`reason`、`suggestion` 文案**。

## 2. 顶层信封语义

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `schemaVersion` | `1` | 契约主版本 |
| `operationId` | `string` | 本次操作唯一追踪 ID |
| `command` | `string` | 规范化子命令名（成功时必为已注册子命令之一，含 `version`、`workspace settle` 及 `stats` 历史子命令） |
| `success` | `boolean` | 整体是否成功（与退出码 `0` 严格等价） |
| `status` | `"completed" \| "failed" \| "cancelled"` | 顶层执行状态 |
| `data` | `object \| null` | 成功时为对应子命令载荷；失败时为 `null` 或部分成功/诊断上下文 |
| `error` | `StructuredError \| null` | 成功时恒为 `null`；失败/取消时必含 `code`、`stage`、`message`、`path`、`osCode` |
| `warnings` | `string[]` | 非阻断提示集合 |

## 3. 稳定退出码表

| 退出码 | 顶层 `status` | 典型 `error.code` | 含义 |
| --- | --- | --- | --- |
| `0` | `completed` | `null` | 命令成功（含 `--dry-run`、只读查询与 `--if-missing skip`） |
| `1` | `failed` | `IO_ERROR`, `GIT_ERROR`, `ACCESS_DENIED`, `DISK_FULL`, `SOURCE_NOT_FOUND`, `FILE_IN_USE`, `BASELINE_TAMPERED`, `PRUNE_PARTIAL_FAILURE`, `RECOVER_PARTIAL_FAILURE` 等 | 运行错误、环境/系统错误或部分失败 |
| `2` | `failed` | `INVALID_ARGUMENT` | 参数或子命令用法无效 |
| `3` | `failed` | `TARGET_EXISTS` | 目标路径、对象或记录已存在 |
| `4` | `failed` | `VOLUME_MISMATCH`, `CLONE_UNSUPPORTED`, `UNSUPPORTED_FILE` | 跨卷、非 ReFS 块克隆卷或不支持的文件形态 |
| `5` | `failed` | `PATH_UNSAFE` | 路径越界、名称非法、身份不匹配或安全边界拒绝 |
| `130` | `cancelled` | `CANCELLED` | 用户取消（Ctrl+C / Ctrl+Break / `CancelToken`） |

## 4. 覆盖子命令清单（46 项）

- 基础与诊断：`version`、`init`、`doctor`、`clone`、`dedup`、`stats`
- 历史统计与可观测性：`stats summary`、`stats history`、`stats versions`、`stats compare`、`stats capacity`、`stats sample`、`stats status`、`stats prune`（注：`stats export` 为专用流式 JSONL/JSON 出口，与 `--json` 互斥）
- 工作空间：`workspace create`、`workspace derive`、`workspace apply`、`workspace settle`、`workspace stats`、`workspace list`、`workspace info`、`workspace remove`、`workspace recover`、`workspace prune-git`、`workspace lease`
- 不可变快照：`snapshot create`、`snapshot list`、`snapshot info`、`snapshot restore`、`snapshot remove`、`snapshot prune`、`snapshot recover`
- 构建基线（兼容）：`baseline create`、`baseline list`、`baseline info`、`baseline remove`、`baseline prune`、`baseline recover`、`baseline apply`
- 受管卷：`volume list`、`volume info`、`volume mount`、`volume create`、`volume recover`、`volume compact-preflight`、`volume automount`

## 5. 统一模式与存储契约字段

- **工作空间模式与块克隆状态**（统一覆盖 `Workspace`、`WorkspaceInfo`、`DeriveReport`、`ExternalApplyReport`、`WorkspaceStatsReport`）：`requestedMode`、`actualMode`、`cloneSupported`、`cloneVerified`、`clonedBytes`、`copiedBytes`；当 `clonedBytes == 0` 时不得报告 `actualMode: "lightweight"`。
- **统计持久化四态与诊断**（`ExternalWorktreeSettleReport`、`StatsSampleReport`、`StatsStatusReport`）：统一通过 `persistenceStatus`（`persisted` / `partial` / `failed` / `disabled`）与 `persisted` 如实汇报落盘结果，绝不提前或虚假返回 `persisted: true`；`stats status` 汇总持久化写入失败诊断（`persistedWriteFailures`、`diagnosticsPath`、`recentDiagnostics`）与含 `sourceFingerprint` 的 `BuildIdentity`。
- **受管卷空间分离统计**（`Volume` 与 `CapacityReport`）：分别区分 `volumeUsedBytes`（卷内使用量）、`imageLength`（镜像逻辑大小）与 `hostAllocatedBytes`（宿主实际分配空间，稀疏镜像按物理压缩分配量统计）。

## 6. 自动化回归验证

`crates/cli/tests/contract.rs` 直接加载 `schemas/yugfs-cli-v1.schema.json`，通过纯 Rust Draft 2020-12 校验器对全部 CLI `--json` 真实输出及核心序列化载荷（成功、失败、部分成功、Dry-Run、取消、Recovery、模式字段）执行持续契约回归测试。

> `dedup` 载荷定义见 `$defs.DedupPlan`（`DedupScopeReport`、`DedupSummary`、`DedupFileInfo`、`ContentGroupReport`、`PlannedClone` 等子定义）；执行时增加 `execution`（`$defs.DedupExecution`），中断时失败载荷为 `$defs.DedupFailureData`。示例见 [CLI 参考的 dedup 章节](../docs/guides/cli-reference.md#yugfs-dedup)。
