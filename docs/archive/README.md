# 历史测试数据与过程文档归档说明

本目录集中归档 `YuG-Agents-FS` 从早期可行性验证（M0 PoC）、受控对照实验到 M1 交付基线的**历史测试报告、实验说明与阶段过程文档**。

> [!NOTE]
> 归档文档均按当时的环境、工具版本与实验口径保留，仅用于追溯技术决策依据和复核历史数据，**不作为现行产品行为或对外契约**。现行用法与架构请查看 [文档中心总导航](../README.md)。

---

## 1. 目录结构

| 路径 | 归档内容 | 说明 |
|---|---|---|
| [benchmarks-summary.md](benchmarks-summary.md) | 实测数据汇总 | 汇总当前产品级实测（官方 Cargo vs `huacnlee/cargo`、多硬链接、5,000 文件压测、安全边界）与早期 M0 关键对照 |
| [experiments/](experiments/) | M0 受控实验报告（10 篇）与早期契约草案 | 覆盖证据审计、构建缓存因果对照、块克隆语义审查、并发与恢复、跨技术栈、设备写入、原生工作卷、同卷性能、pnpm 恢复对照及早期技术决策 |
| [milestones/](milestones/) | 早期里程碑基线与交接文档（3 篇） | 归档 [M0 总体设计与验证基线](milestones/m0-design-and-validation-baseline.md)、[M0 跨技术栈验证计划](milestones/m0-validation-plan.md) 和 [M1 开发交接与验收清单](milestones/m1-handoff.md) |
| [benchmarks/legacy-refs-poc/](../../benchmarks/legacy-refs-poc/) | 原始 PoC 报告、脚本与原始日志 | 包含原始 ReFS 可行性验证两份完整报告及 Phase 2–6 / 补充实验 1–6 的原始 JSON、脚本、日志与 `SHA256SUMS` |
| [benchmarks/results/](../../benchmarks/results/) | M0 受控实验原始批次数据 | 按运行批次保存环境快照、编译消息 JSONL、性能样本、故障恢复和卷实验日志 |

---

## 2. 原始 PoC 与 M0 实验报告索引

### 2.1 原始 ReFS 轻量 Worktree 可行性报告（已归档至 `benchmarks/legacy-refs-poc/`）

- [Windows ReFS Lightweight Worktree 可行性技术验证报告](../../benchmarks/legacy-refs-poc/results/windows-refs-lightweight-worktree-poc-report.md)（Phase 2–6 初始验证）
- [Windows ReFS Lightweight Worktree 补充验证报告](../../benchmarks/legacy-refs-poc/results/windows-refs-lightweight-worktree-supplement-report.md)（完整 37.79 GiB NSH、并发写入、缓存失效、中断恢复、15 轮周期等 6 项补充实验）

### 2.2 M0 受控专题实验报告（`docs/archive/experiments/`）

| 报告 | 主题与核心结论 |
|---|---|
| [audit.md](experiments/audit.md) | 原始 PoC 证据审计：复算历史指标、识别旧脚本覆盖与采样局限 |
| [cache-control.md](experiments/cache-control.md) | 构建缓存因果对照（A–F 组）：拆分 ReFS 块克隆、普通复制、`huacnlee/cargo` 与 `sccache` 各自贡献 |
| [clone-correctness.md](experiments/clone-correctness.md) | Win32 块克隆 API 审查与文件语义边界 |
| [consistency-recovery.md](experiments/consistency-recovery.md) | 并发构建一致性、合作式租约、6 阶段强杀与取消恢复实测 |
| [cross-stack.md](experiments/cross-stack.md) | 混合仓库（Rust / NSH / React+Vite / .NET）跨技术栈与 13 项规划合并样本 |
| [device-writes.md](experiments/device-writes.md) | 逻辑量、块克隆量、显式读写、卷占用、VHDX 长度与设备写入统计口径 |
| [native-volume.md](experiments/native-volume.md) | Windows 原生 VHDX 创建、ReFS 格式化、目录挂载与 6 轮重挂回归 |
| [performance.md](experiments/performance.md) | 同卷 72 组热态性能与 1/4/8/16 线程可扩展性对照 |
| [pnpm-restore.md](experiments/pnpm-restore.md) | pnpm 10.27.0 离线安装与依赖树 Junction 重建/路径修正对照 |
| [decision-log.md](experiments/decision-log.md) | M0 阶段模块边界与技术选型决策备忘 |
| [result.schema.json](experiments/result.schema.json) | M0 阶段的工作空间结果 JSON Schema 草案（供 `benchmarks/scripts/contract.ps1` 校验历史样本） |

---

## 3. 历史数据复核与安全提醒

- **只读复核历史批次**（不执行磁盘管理或重跑构建），操作说明见 [实验复跑与批次说明](../../benchmarks/README.md)：
  ```powershell
  python -X utf8 -B benchmarks/scripts/verify.py
  python -X utf8 -B benchmarks/scripts/check_stacks.py
  python -X utf8 -B benchmarks/scripts/check_pnpm_compare.py
  ```
- **禁止直接重放旧 PoC 脚本**：`benchmarks/legacy-refs-poc/scripts/` 中的历史脚本包含固定目录清理与强制移除逻辑，且原始 `refs-clone` 存在截断已有目标的风险，绝不能对真实用户路径执行。
- **统计口径区分**：历史 PoC 报告中的 `MB`/`GB` 按 PowerShell `1MB`/`1GB` 解释为 `MiB`/`GiB`；现行产品统计统一使用精确字节、毫秒及独立的逻辑量/克隆量/显式读写量/宿主占用口径。
