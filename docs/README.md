# YuG-Agents-FS 文档中心

欢迎来到 **YuG-Agents-FS（YuGFS）** 文档中心。本目录按读者角色与功能类别组织，区分**现行有效文档**、**重构专题实验**与**历史归档数据**。

---

## 按角色快速进入

- **我想快速上手通用 COW 工作空间**：先看 [项目首页 README](../README.md) → [快速上手指南](guides/getting-started.md) → [CLI 命令与契约参考](guides/cli-reference.md)
- **我从旧版（Standard / Baseline / Profiles）升级**：看 [架构变更与迁移指南](guides/migration.md)
- **我想对接 JSON 契约或通过 Rust 库集成**：看 [CLI JSON Schema 契约说明](../schemas/README.md)、[CLI JSON Schema（v1）](../schemas/yugfs-cli-v1.schema.json) 与 [配置与 Rust Library 集成](guides/configuration.md)
- **我负责团队环境搭建与日常运维**：看 [团队运维、VHDX 诊断与故障恢复手册](guides/operations.md)
- **我想了解全量功能、需求与后续规划**：看 [功能清单](features.md)、[产品需求文档](requirements.md)、[待开发与路线图](roadmap.md)
- **我参与核心引擎开发或代码审查**：看 [总体系统架构](design/architecture.md)、[Snapshot Engine](design/snapshot-engine.md) 与 [Statistics 与性能实测](design/statistics-and-performance.md)
- **我想追溯实测数据与实验依据**：看 [通用 COW 专题实验](experiments/architecture-decision.md)、[Phase 4 原始数据](../benchmarks/results/phase4-formal/phase4_stacks_and_perf.json) 与 [历史归档](archive/README.md)

---

## 文档分类总览

### 1. 使用说明、迁移与接口契约（`docs/guides/`、`schemas/`、`skills/`）

| 文档 | 内容说明 |
|---|---|
| [快速上手指南](guides/getting-started.md) | 零配置创建默认 Lightweight 工作空间、`--ref`/`--current`/`--snapshot` 场景示例、透明共存与统计查看 |
| [CLI 命令与契约参考](guides/cli-reference.md) | 完整 CLI 命令用法（`workspace`、`snapshot`、`stats`、`volume`、`clone`、`doctor` 及旧 `baseline` 兼容）、JSON 信封与退出码 |
| [架构变更与迁移指南](guides/migration.md) | 默认 Lightweight 切换、旧 Baseline 数据保留、Project Profiles/BuildFacts 精简明细与升级迁移步骤 |
| [CLI JSON Schema 定义（v1）](../schemas/yugfs-cli-v1.schema.json) | Draft 2020-12 机器可校验正式契约文件，覆盖全部子命令与失败/取消载荷 |
| [配置与 Rust Library 集成](guides/configuration.md) | `yugfs-core` Rust API 示例与旧 `.yug-workspace.toml` 兼容说明 |
| [日常运维与恢复手册](guides/operations.md) | 权限边界、开机自动挂载、双侧容量与 `volume compact-preflight` 预检、安全删除、受限 Git 清理与异常恢复 |
| [Coding Agent Skill](../skills/yugfs/SKILL.md) | 面向 Coding Agent 的新版通用轻量化工作空间操作规范与错误码速查 |

### 2. 产品规格与规划

| 文档 | 内容说明 |
|---|---|
| [功能清单](features.md) | 按模块梳理已实现能力、外部工具透明兼容性实测矩阵与安全边界 |
| [产品需求文档](requirements.md) | 通用轻量化工作空间定位、核心架构原则、功能需求与非目标 |
| [待开发与路线图](roadmap.md) | 里程碑完成度、P0 稀疏 VHDX 在线回收规划与剩余风险清单 |
| [主动内容去重开发计划](active-deduplication-plan.md) | 整文件与 64 KiB 混合去重的安全边界、收益口径、实施阶段和验收条件，见[首版验收报告](experiments/whole-file-acceptance.md) |

### 3. 架构与详细设计（`docs/design/`）

| 文档 | 内容说明 |
|---|---|
| [总体系统架构](design/architecture.md) | 目标分层架构、核心原则、仓库代码布局、零重复基础设施与安全模型 |
| [存储引擎设计](design/storage-engine.md) | 文件级 COW 策略、闭合硬链接 `PreserveInternal`/`SplitInternal`、进程内批量执行与路径安全 |
| [Snapshot Engine 设计](design/snapshot-engine.md) | 共享 `workspace/immutable/` 基础设施、版本化 Manifest、Git 引用保活、原始只读属性恢复与防篡改校验 |
| [Statistics 与性能实测](design/statistics-and-performance.md) | 轻量统计、`FSCTL_GET_RETRIEVAL_POINTERS` 深度物理簇探针与 Phase 4 真机实测数据 |
| [统计与可观测性设计](design/statistics-and-observability.md) | 本地 SQLite 历史库、`BuildIdentity`、终态单次事件采集、显式容量/深度采样、版本对比与 CLI 契约 |
| [工作卷管理设计](design/volume-manager.md) | 动态 VHDX、Operation Journal、异常恢复、双侧容量预检与 `compact-preflight` |
| [工作空间生命周期与安全保护设计](design/workspace-lifecycle.md) | 工作空间状态机、非 Git 普通目录支持、安全删除、协作式 Lease 与受限 Git 清理 |
| [存储能力与 ReFS 解耦设计](design/storage-capability-decoupling.md) | `standard` 模式脱离 ReFS 强依赖（支持 NTFS 等常规卷）的后续演进设计 |
| [Project Profiles 历史设计（已降级为可选兼容）](design/project-profiles.md) | 旧版项目识别与缓存兼容模型参考（不再作为通用工作空间创建的必经流程） |

### 4. 实验与历史归档（`docs/experiments/`、`docs/work-logs/`、`docs/archive/`）

| 目录 / 文档 | 内容说明 |
|---|---|
| [通用 COW 架构重构专题实验](experiments/architecture-decision.md) | 9 篇重构前专项实验报告（通用目录、Git、Cargo、跨栈、并行收益、性能、Snapshot、在线回收） |
| [开发日志总索引](work-logs/README.md) | M1–M4 阶段实现与验收工作记录 |
| [历史归档总说明](archive/README.md) | M0 早期实验报告与历史基准归档 |
