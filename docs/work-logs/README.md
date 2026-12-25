# 开发日志总索引

本目录按里程碑时间线记录 `YuG-Agents-FS` 各阶段的实现落地、真机验收数据、问题排查与复验结论。

> 早期 M0 可行性验证与对照实验记录已归档至 [docs/archive/](../archive/README.md)。

---

## 里程碑日志清单

| 里程碑 | 日期 | 日志文档 | 核心交付与验收摘要 |
|---|---|---|---|
| **M1 首轮** | 2026-12-24 | [m1-acceptance.md](m1-acceptance.md) | 完成 Cargo Workspace（`core` + `cli`）、ReFS 块克隆、路径句柄锚定、Windows 原生 VHDX 创建/目录挂载与 CLI JSON 契约首轮验收，附 [M1 基准原始数据](m1-performance.csv) |
| **M1 补充** | 2026-12-24 | [m1-final.md](m1-final.md) | 补齐全新镜像一次性建卷、受限令牌权限边界、在线换链与锁卷拒绝、`Ctrl+C`/`Ctrl+Break` 退出码 130、磁盘写满（`DISK_FULL`）与多工具路径兼容性复核 |
| **M2 工作空间** | 2026-12-25 | [m2-workspace.md](m2-workspace.md) | 落地原生 Git Worktree、`yugfs init`、Project Profiles 自动识别与受控缓存继承；修复跨挂载点路径检查、clean 过滤器只读隔离、并发初始化竞争等并完成复验 |
| **M3 基线与加固** | 2026-12-25 | [m3-baseline-and-hardening.md](m3-baseline-and-hardening.md) | 落地工作空间生命周期与异常恢复、不可变 Baseline、完整 `.yug-workspace.toml`、稀疏文件、pnpm 联接与路径修正、Cargo 树内闭环多硬链接 CoW 拆分、跨权限锁、非管理员日常运行、`doctor` 诊断与官方/`huacnlee` Cargo 实测对照 |
| **M4 安全加固与工程质量** | 2026-12-25 | [m4-security-hardening.md](m4-security-hardening.md) | 基于 `124525a`/`52cbde0` 源码审查落地工作空间删除保护与协作式 Lease、受限 `workspace prune-git`、Volume Operation Journal/`volume recover`/双侧容量预检、Baseline 流式 SHA-256 内容完整性与只读保护、`BuildFacts` 事实模型增强、核心模块单一职责拆分、统一故障注入、正式 CLI JSON Schema v1 与 Windows CI |
