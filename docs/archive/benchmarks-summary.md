# 实测数据与历史对照汇总

本文集中汇总 `YuG-Agents-FS` 的两类测试数据：

1. **现行产品实测数据**（2026-12-25，基于当前 `yugfs` 正式代码与隔离 ReFS 受管卷）
2. **早期 M0 可行性与对照实验汇总**（2026-12-24，原始实验资产见 [archive/experiments/](experiments/) 与 [benchmarks/](../../benchmarks/README.md)）

---

## 1. 现行产品实测数据（2026-12-25）

> 测试环境：Windows 11（Build 22631）、官方 Rust/Cargo 1.96.0、`huacnlee/cargo` 1.102.0（0.103.0-5）、Git 2.55.0、Git LFS 3.7.1、Node 24.18.0、.NET SDK 11.0.100；隔离 ReFS 受管动态 VHDX 卷（`bc0c-18f43a2edfa0ccc4-1`，4 KiB 簇），独立环境变量，测试后安全分离镜像。

### 1.1 官方 Cargo vs `huacnlee/cargo` 同项目对照（43 crate 真实项目）

样本：离线完整克隆本仓库（`yugfs-core` + `yugfs`，共 43 个 crate），Release 构建（`--release --offline --locked`）。

| 对比维度 | 官方 Cargo 1.96.0 + `yugfs` Baseline (`lightweight`) | `huacnlee/cargo` 1.102.0 + `yugfs` (`standard`) |
|---|---|---|
| 主仓冷构建耗时 | **36,328 ms**（编译 43 crates） | **33,891 ms**（构建 50 单元） |
| 产物目录分布 | 本地 `target/`：**247.9 MB**（427 文件，含 **34 项多硬链接**） | 本地 `target/`：**4.97 MB**（6 文件，最终 `.exe`/`.pdb`）；全局 `CARGO_HOME/targets/`：**231.6 MB**（853 文件） |
| Baseline 捕获 | **726 ms**，块克隆 **247.5 / 247.9 MB（99.85%）**，基线内 0 多硬链接 | 无需 Baseline |
| 创建新工作空间 | **531 ms**（检出源码 + 轻量继承 `target/`） | 直接 `git worktree add` |
| 新工作空间首次构建（未改码） | **10,572 ms**（**41 Fresh**，2 个本地 crate 因路径迁移重编） | **134 ms**（**50 Fresh，0 重编**） |
| 改 1 行 CLI 源码后重编 | **1,415 ms**（**42 Fresh**，仅重编 1 个 crate） | **双工作空间真并发**：`ws1` **2,888 ms**、`ws2` **1,535 ms**（均 **49 Fresh，1 重编**） |
| 并发隔离表现 | 每个工作空间独立 `target/`，物理与锁 100% 隔离 | 双工作空间同时执行 `cargo build --release` 均退出 0，产物路径独立、无锁报错、无互覆盖 |

**要点补充**：
- 若构建脚本绕过 `PATH` 直接调用官方 `cargo`（如 NSH 的 `node scripts/nsh.mjs build`），`huacnlee/cargo` 不生效，需采用 `yugfs` Baseline + `lightweight` 继承本地 `target/`。
- 在含 `build.rs` 与 `rerun-if-changed` 的小项目（`fork-small`）上，`huacnlee/cargo` 双工作空间真并发改码编译（595 ms / 453 ms）输出完全隔离（`CORE_FORK_A:BUILD_FORK_A` vs `CORE_FORK_B:BUILD_FORK_B`）。

### 1.2 Cargo 多硬链接 CoW 拆分与 `build.rs` / `cargo clean` 隔离

样本：含 `corelib` + `demo_app` + `build.rs`（`cargo:rerun-if-changed=version.txt`）的本地工作区（`cold_debug = 768 ms`，`cold_release = 493 ms`，`target/` 共 148 文件，含 **22 项真实多硬链接**）：
- `baseline create --mode lightweight --task cargo` 自动验证树内闭环硬链接，按 ReFS CoW 拆分为独立单链接副本（基线内 `multi_hardlinks = 0`）。
- 继承后的 `ws-a` 二次无修改构建 **0 重编**；修改 Rust 源码与 `version.txt` 后，debug 与 release 顶层 `.exe` 均正确刷新，而 `ws-b` 与主仓输出保持不变。
- `ws-a` 执行 `cargo clean` 删除其 `target/` 后，`ws-b`、Baseline 与主仓 100% 完好且可继续运行和构建。

### 1.3 大规模目录树、稳定性与安全边界实测

| 验证项 | 实测结果 |
|---|---|
| **5,000 文件目录树**（混合小文件与 4 KiB 整簇） | `baseline create` **1,767 ms**（扫描 **194 ms**，计划内存 `planBytes` **1.20 MiB**）；`workspace create --baseline` **1,618 ms** |
| **稀疏文件（ReFS 实盘）** | 0 B、对齐多空洞、非对齐尾部数据、非对齐尾部空洞全部保留 `FILE_ATTRIBUTE_SPARSE_FILE` 与空洞布局，精确分离 `sparseHoleBytes`，删源后哈希一致 |
| **pnpm 联接与元数据修正** | 支持工作树直传与 Baseline 封存两条链路，重建内部 `.pnpm` 与跨子包 `apps/ui` 目录 Junction，修正 `.modules.yaml` / `.pnpm-workspace-state-v1.json` 且验证零源路径残留 |
| **复杂 Git（离线 LFS 过滤器 + 本地子模块）** | `--dry-run` 零触发外部 clean/smudge 过滤器；检出不自动拉取子模块；`workspace remove` 干净删除且不伤子模块源仓 |
| **运行中中断与恢复** | 对 5,000 文件传输中的 `yugfs workspace create` 进程组发送 `CTRL_BREAK_EVENT`，退出码 130、JSON 完整，`workspace recover` 彻底清理残留 |
| **受限（非管理员）令牌** | 已挂载受管 ReFS 卷上：`volume info`、`doctor`、8,192 B ReFS 块克隆、日常 `workspace *` / `baseline *` 全部正常；`volume create` / `volume mount` 严格返回 `ACCESS_DENIED` |
| **删除与防篡改边界** | 跨项目嵌套工作空间、同名重建、路径互换、子目录外链、篡改 Baseline 插入硬链接、活跃 `.cargo-lock`（含 `target/debug/.cargo-lock`）全部准确拦截 |

### 1.4 M1 存储引擎基准测量（Release 独立 CLI，无盘符受管 ReFS 入口）

原始观测数据见 [m1-performance.csv](../work-logs/m1-performance.csv)（三轮中位数与范围，单位 ms，热元数据缓存）：

| 分组 | 扫描 | 首项 | 传输 | 总耗时 | 每轮克隆 / 写入 B | 计划容量 / 轮询峰值工作集 |
|---|---:|---:|---:|---:|---:|---|
| 4 × 64 MiB 大文件 | 0 (0–0) | 10 (8–15) | 9 (7–31) | 13 (10–35) | 268,435,456 / 0 | 928 B / 6.17 MB |
| 20,000 × 256 B 小文件 | 544 (538–548) | 551 (545–554) | 1,894 (1,886–1,970) | 2,437 (2,436–2,518) | 0 / 5,120,000 | 3.83 MB / 11.24 MB |
| 11 文件混合目录 | 1 (0–2) | 8 (7–9) | 7 (7–8) | 12 (11–13) | 49,152 / 12,815 | 3,053 B / 6.12 MB |
| 314 文件 `node_modules` | 10 (10–12) | 19 (17–20) | 32 (32–33) | 46 (45–47) | 26,857,472 / 427,014 | 76,374 B / 6.58 MB |

---

## 2. 早期 M0 受控实验核心结论（2026-12-24）

以下为早期技术选型与架构验证阶段的关键对照结论，详细过程与原始批次路径见对应专题报告：

| 实验专题 | 样本与条件 | 关键结果 | 原始报告 |
|---|---|---|---|
| **Rust 扩展缓存因果对照** | 156 crates，官方 Cargo 1.97.0 禁用 wrapper | Standard 冷编 62.44 s（重编 156 包）；Copy 继承创建 2.99 s + 构建 6.52 s（重编 2 包）；ReFS 轻量继承创建 0.52 s + 构建 8.53 s（重编 2 包） | [cache-control.md](experiments/cache-control.md) |
| **NSH 真实构建对照** | 实际 `node scripts/nsh.mjs build`（~877 MiB 根 `target` + `.nsh`） | 冷构建 65.3 s；轻量继承创建后首次构建 7.01–7.3 s | [cache-control.md](experiments/cache-control.md) |
| **大目录块克隆（PoC 历史口径）** | 37.75 GiB / 44,424 文件（43,864 非空 + 560 空） | 8 线程中位数 6.389 s（卷内增量 216.69 MiB）；16 线程单次 5.249 s（159.06 MiB） | [audit.md](experiments/audit.md) |
| **pnpm 离线安装 vs 依赖树恢复** | pnpm 10.27.0 混合夹具（2,403 普通文件 + 99 Junction） | 热 Store 离线硬链接安装中位 566 ms；已有基线恢复与路径修正中位 131 ms（准备基线约 651 ms） | [pnpm-restore.md](experiments/pnpm-restore.md) |
| **并发与中断恢复原型** | 合作式锁、6 阶段强杀、2,048 文件运行中取消 | 证实仅探测文件锁不能保证快照一致；验证强杀与取消后精准清理归属对象、不伤用户成果 | [consistency-recovery.md](experiments/consistency-recovery.md) |
| **原生 VHDX 与目录挂载** | 52 GiB 动态镜像，Rust 直调 Win32 + WMI | 跑通无盘符目录挂载、跨进程读取、占用保护与 6 轮安全重挂；证实直接分离会导致重挂数据异常 | [native-volume.md](experiments/native-volume.md) |
