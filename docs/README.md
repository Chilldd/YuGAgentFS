# YuG-Agents-FS 文档中心

欢迎来到 **YuG-Agents-FS** 文档中心。本目录按读者角色与功能类别组织，区分**现行有效文档**与**历史归档数据**。

---

## 按角色快速进入

- **我想快速上手使用 `yugfs`**：先看 [项目首页 README](../README.md) → [快速上手与选型指南](guides/getting-started.md) → [CLI 命令与契约参考](guides/cli-reference.md)
- **我想对接 JSON 输出契约或通过 Rust 库集成**：看 [CLI JSON Schema 契约说明](../schemas/README.md)、[CLI JSON Schema（v1）](../schemas/yugfs-cli-v1.schema.json) 与 [配置与 Rust Library 集成](guides/configuration.md)
- **我负责团队环境搭建与日常运维**：看 [团队运维、重挂与故障恢复手册](guides/operations.md)
- **我想了解全量功能、需求与后续规划**：看 [功能清单](features.md)、[产品需求文档](requirements.md)、[待开发与路线图](roadmap.md)
- **我参与核心引擎开发或代码审查**：看 [架构与详细设计](design/architecture.md) 与 [开发日志](work-logs/README.md)
- **我想追溯实测数据与早期 PoC 证据**：看 [历史测试数据与归档说明](archive/README.md)

---

## 文档分类总览

### 1. 使用说明与接口契约（`docs/guides/`、`schemas/`）

| 文档 | 内容说明 |
|---|---|
| [快速上手与选型指南](guides/getting-started.md) | 环境准备、不同技术栈与 Cargo 版本的最佳实践选型、从零建卷到并发开发全流程 |
| [CLI 命令与契约参考](guides/cli-reference.md) | 全部 23 个子命令完整用法、`--dry-run` / `--json` 统一输出契约、错误码与退出码表 |
| [CLI JSON Schema 契约说明](../schemas/README.md) | `schemaVersion: 1` 兼容性演进规则、顶层信封语义、稳定退出码与自动化回归说明 |
| [CLI JSON Schema 定义（v1）](../schemas/yugfs-cli-v1.schema.json) | Draft 2020-12 机器可校验正式契约文件，覆盖全部 23 个子命令与失败/取消载荷 |
| [配置与 Rust Library 集成](guides/configuration.md) | `.yug-workspace.toml` 完整字段说明、优先级与安全红线、`yugfs-core` Rust API 示例 |
| [日常运维与恢复手册](guides/operations.md) | 权限边界、重启重挂与开机自动挂载、双侧容量与 VHDX 膨胀监控、工作空间安全删除、受限 Git 清理、卷与基线故障恢复 |
| [Coding Agent Skill](../skills/yugfs/SKILL.md) | 面向 Coding Agent 的自包含 `yugfs` 工作流、安全红线与错误码处置速查（可链接至全局 skills 目录） |

### 2. 产品规格与规划

| 文档 | 内容说明 |
|---|---|
| [功能清单](features.md) | 按模块梳理已实现功能、技术栈支持矩阵、受控条件能力与明确安全边界 |
| [产品需求文档](requirements.md) | 业务痛点、目标用户、功能性需求、非功能性需求、安全与部署约束、验收总纲 |
| [待开发与路线图](roadmap.md) | 里程碑完成度总览、M4 安全加固完成项、Standard/ReFS 解耦规划与待补验证清单 |

### 3. 架构与详细设计（`docs/design/`）

| 文档 | 内容说明 |
|---|---|
| [总体系统架构](design/architecture.md) | 分层架构、模块职责边界、仓库代码布局、Baseline 与工作空间生命周期设计 |
| [存储引擎设计](design/storage-engine.md) | 能力探测、ReFS 块克隆执行路径、路径安全、稀疏文件、并发预算与发布语义 |
| [存储能力与 ReFS 解耦设计](design/storage-capability-decoupling.md) | `standard` 模式脱离 ReFS 强依赖（支持 NTFS 等常规卷）与块克隆能力分层的演进设计 |
| [工作卷管理设计](design/volume-manager.md) | Windows 原生动态 VHDX 创建、ReFS 格式化、目录挂载、Operation Journal、异常恢复与双侧容量预检 |
| [工作空间生命周期与安全保护设计](design/workspace-lifecycle.md) | 工作空间状态机、安全删除保护、协作式租约（Lease）、受限 Git 清理与 Baseline 内容完整性保护 |
| [Project Profiles 设计](design/project-profiles.md) | 多项目自动识别、任务声明合并、BuildFacts 事实模型与兼容性判定、pnpm 恢复机制 |

### 4. 开发日志（`docs/work-logs/`）

| 文档 | 内容说明 |
|---|---|
| [开发日志总索引](work-logs/README.md) | 按里程碑（M1 / M2 / M3 / M4）记录架构落地、问题修复、安全加固与真机验收脉络 |
| [M1 首轮验收记录](work-logs/m1-acceptance.md) | 存储引擎、工作卷与 CLI 契约首轮验收及基准测量（附 [原始 CSV](work-logs/m1-performance.csv)） |
| [M1 补充验收记录](work-logs/m1-final.md) | 全新镜像建卷、受限令牌、换链与空间不足等安全边界复核 |
| [M2 工作空间验证记录](work-logs/m2-workspace.md) | Git Worktree 创建、Profiles 识别、过滤器隔离与修复后复验 |
| [M3 基线、恢复与加固日志](work-logs/m3-baseline-and-hardening.md) | 不可变 Baseline、生命周期恢复、稀疏文件、pnpm 联接修正、Cargo 硬链接拆分与实测对照 |
| [M4 安全加固与工程质量验证日志](work-logs/m4-security-hardening.md) | 源码核查清单、安全删除与 Lease、卷日志与恢复、双侧容量预检、Baseline 完整性、模块拆分、故障注入/Schema/CI 与实测汇总 |

### 5. 历史测试数据与过程归档（`docs/archive/`）

| 文档 / 目录 | 内容说明 |
|---|---|
| [历史归档总说明](archive/README.md) | 历史数据边界说明、原始 PoC 报告入口与只读复核脚本用法 |
| [实测数据汇总](archive/benchmarks-summary.md) | 当前产品实测（官方 Cargo vs `huacnlee/cargo`、多硬链接、5,000 文件树等）与 M0 关键对照汇总 |
| [M0 专题实验报告](archive/experiments/audit.md) | 早期 10 篇受控实验报告与 M0 结果 Schema 草案（位于 `docs/archive/experiments/`） |
| [早期里程碑基线归档](archive/milestones/m1-handoff.md) | M0 总体基线、M0 验证计划与 M1 开发交接清单（位于 `docs/archive/milestones/`） |
| [实验脚本与原始数据](../benchmarks/README.md) | 可复核的原始 JSON 批次、日志、测试夹具与复核脚本 |
