# YuGFS 主动内容去重可行性实验报告

> 本报告记录 YuGFS 主动内容去重研究的全部实验设计、实测数据、关键发现与原始产物索引。技术背景与架构决策分析见配套文档 [active-deduplication-research.md](active-deduplication-research.md)。

---

## 一、实验环境与资产清单

### 1. 硬件与系统环境（均经命令行实测采集）

| 项目 | 实测配置 |
| --- | --- |
| 操作系统 | Microsoft Windows 11 家庭版 `10.0.22631`（Build 22631 / 23H2） |
| CPU / 内存 | Intel Core i5-14400F（10 核 16 线程）/ 15.83 GiB RAM |
| 目标受管卷 | `D:\YuG-Workspaces-Sparse\yugfs.volume\`（GUID `\\?\Volume{10b9196b-7de6-4229-90a7-20964d78bb40}\`） |
| 文件系统参数 | **ReFS 3.10**，`blockRefcounting = true`，簇大小 **4,096 B（4 KiB）**，逻辑扇区 512 B，物理扇区 4096 B，默认校验和 `CHECKSUM_TYPE_NONE`，卷容量 150 GiB（空闲约 130.6 GiB），USN Journal 默认非活动 |
| 工具链 | 官方 Rust/Cargo `1.97.0-x86_64-pc-windows-msvc`；本机默认 `huacnlee/cargo 0.103.0-6` (`rustc 1.96.0`)；.NET SDK `9.0.306` / `10.0.100` / `11.0.100`（`net8.0` 运行时）；Node `v24.18.0`、npm `11.16.0`、pnpm `10.11.0`；Git `2.55.0.windows.3`；Python `3.14.6`；`yugfs` CLI |
| 隔离原则 | 所有实验严格运行在 `D:\YuG-Workspaces-Sparse\yugfs.volume\_dedup_exp_sandbox\`，不触碰原始仓库及正式工作空间；实验结束后已清理全部临时沙盒目录。 |

### 2. 实验源码、测试脚本与原始数据索引

- **独立 Rust PoC 工具**（独立 `[workspace]`，对主仓 `Cargo.toml` 和 `crates/` 零侵入）：
  - [benchmarks/dedup_lab/Cargo.toml](../../benchmarks/dedup_lab/Cargo.toml)
  - [benchmarks/dedup_lab/src/refs.rs](../../benchmarks/dedup_lab/src/refs.rs)（ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` / `_EX`、`FSCTL_GET_RETRIEVAL_POINTERS`、元数据/DACL/Integrity/Sparse 与进程资源采样）
  - [benchmarks/dedup_lab/src/probe.rs](../../benchmarks/dedup_lab/src/probe.rs)（底层能力与基础正确性矩阵实验）
  - [benchmarks/dedup_lab/src/concurrency.rs](../../benchmarks/dedup_lab/src/concurrency.rs)（并发安全、句柄共享模式与崩溃强杀实验）
  - [benchmarks/dedup_lab/src/schemes.rs](../../benchmarks/dedup_lab/src/schemes.rs)（方案 A 整文件、方案 B 固定块、方案 C FastCDC / Aligned-4K CDC 及 SQLite 增量索引引擎）
  - [benchmarks/dedup_lab/src/bench_io.rs](../../benchmarks/dedup_lab/src/bench_io.rs)（extent 碎片化与 `FILE_FLAG_NO_BUFFERING` I/O 衰减测试）
  - [benchmarks/dedup_lab/src/main.rs](../../benchmarks/dedup_lab/src/main.rs)（CLI 与同卷 `clone-tree` 辅助）
- **自动化实验编排脚本**：[benchmarks/scripts/dedup_experiments.py](../../benchmarks/scripts/dedup_experiments.py)
- **原始 JSON 实验数据**（全部保存于 [benchmarks/results/dedup-research/](../../benchmarks/results/dedup-research/)）：
  1. [01_probe_refs.json](../../benchmarks/results/dedup-research/01_probe_refs.json) — ReFS 底层能力、对齐尾部、Sparse/Integrity、引用上限与基础正确性矩阵
  2. [01b_reclaim_timeline.json](../../benchmarks/results/dedup-research/01b_reclaim_timeline.json) — 128 MiB 原地去重后 0~12 秒卷空间异步回收曲线
  3. [02_concurrency.json](../../benchmarks/results/dedup-research/02_concurrency.json) — 共享模式防 TOCTOU、不安全静默覆盖复现、活写干扰、8 线程并发与中途强杀崩溃恢复
  4. [03_bench_io.json](../../benchmarks/results/dedup-research/03_bench_io.json) — 32 MiB 连续 vs 整文件克隆 vs 64K/4K 碎片化读写与 COW 性能
  5. [04a_stack_rust_huacnlee.json](../../benchmarks/results/dedup-research/04a_stack_rust_huacnlee.json) — Rust + `huacnlee/cargo` 3 工作空间实测
  6. [04b_stack_rust_official_cargo.json](../../benchmarks/results/dedup-research/04b_stack_rust_official_cargo.json) — Rust + 官方 Cargo 1.97.0 3 工作空间实测
  7. [05_stack_nsh_yug_git.json](../../benchmarks/results/dedup-research/05_stack_nsh_yug_git.json) — Rust + NSH 真实 `YuG-Git`（扩展 3 WS + 完整 18.5 GiB NSH Target × 3）实测
  8. [06_stack_dotnet.json](../../benchmarks/results/dedup-research/06_stack_dotnet.json) — .NET 9 / net8.0 3 工作空间（Debug + Release + 清理重建）实测
  9. [07_stack_node.json](../../benchmarks/results/dedup-research/07_stack_node.json) — Node.js React+Vite（npm 3 WS 与 pnpm 3 WS 对照）实测
  10. [08_scale_and_incremental.json](../../benchmarks/results/dedup-research/08_scale_and_incremental.json) — 1/3/5/10/20 规模三模式对照、多轮生命周期与 SQLite 增量索引基准
  11. [09_scheme_b_real_exec.json](../../benchmarks/results/dedup-research/09_scheme_b_real_exec.json) — 方案 B（64 KiB 与 16 KiB）在官方 Cargo 3 工作空间上的真实端到端执行、碎片化与构建验证

### 3. 统计口径声明

沿用 YuGFS `crates/core/src/stats/deep.rs` 的物理簇统计口径：
- **逻辑大小（`total_logical_bytes`）**：各唯一 `FileId`（已硬链接去重）的 `EndOfFile` 之和。
- **有效物理占用（`eff_phys`）**：`deduped_physical_bytes`（经扫描线按 LCN 去重后的唯一物理簇 + 共享物理簇）+ `unallocated_or_delayed_bytes`（非稀疏刚写入尚未刷盘的 `LCN = -1` 延迟分配簇）。
- **逻辑重复字节（`logical_duplicate_bytes`）**：同内容副本（不含主本）的逻辑字节之和，**包含已经通过 COW 物理共享的数据**。
- **已物理共享字节（`already_physically_shared_bytes`）**：经 `FSCTL_GET_RETRIEVAL_POINTERS` 验证与主本映射到完全相同 LCN 的字节数。
- **实际可新回收物理字节（`reclaimable_physical_bytes`）**：内容相同但目前映射到不同 LCN（或延迟分配）且按物理簇去重计数的真实可释放字节数，**绝不将已共享数据重复计入节省空间**。

---

## 二、实验 1：ReFS 底层机制与基础正确性矩阵

数据来源：[01_probe_refs.json](../../benchmarks/results/dedup-research/01_probe_refs.json)、[01b_reclaim_timeline.json](../../benchmarks/results/dedup-research/01b_reclaim_timeline.json)。

### 1. 原地去重与 ReFS 后台异步空间回收曲线

构造 2 个独立 128 MiB 相同文件 `a_128m.bin`、`b_128m.bin`（创建使卷可用空间减少 `286.03 MiB`，含数据与元数据预留），随后对 `b_128m.bin` 原地执行 `FSCTL_DUPLICATE_EXTENTS_TO_FILE`（不删除、不重建）：

| 观测时间点 | 卷可用空间变化（相对去重前） | 物理 LCN 状态 |
| --- | ---: | --- |
| T = +0.0 s（调用完成瞬间） | `+0.00 MiB` | `a` 与 `b` 物理 LCN **立即 100% 重合** `[(0,502,27244153),(502,32768,27244656)]` |
| T = +0.5 s ~ +5.0 s | `-0.66 MiB` | ReFS 元数据缓冲，旧簇尚未回收 |
| T = +8.0 s | `-0.03 MiB` | 仍待 Checkpoint |
| **T = +12.0 s** | **`+158.27 MiB`** | **ReFS 完成后台 Checkpoint，128 MiB 旧重复物理块及关联预留全部归还卷可用空间** |
| 删除共享副本 `b` 后 | `+158.33 MiB`（仅差 +0.06 MiB） | 证明 `b` 的原有重复块早已被彻底释放 |

### 2. 对齐边界、非对齐尾部与 `< 4 KiB` 小文件实测

| 样本大小 | 传精确长度调用 | 传 `round_up(size, 4096)` 调用 | `round_up` 后实测物理共享字节 | 传 `floor(size/4096)*4096` 共享字节 | 内容 SHA-256 校验 |
| ---: | --- | --- | ---: | ---: | --- |
| 1 B | 失败 `os error 50` | 返回 `OK` | **0 B** | — | 通过 |
| 512 B | 失败 `os error 50` | 返回 `OK` | **0 B**（落盘后占 1 独立簇） | — | 通过 |
| 4,095 B | 失败 `os error 50` | 返回 `OK` | **0 B**（落盘后占 1 独立簇） | — | 通过 |
| 4,096 B | 返回 `OK` | 返回 `OK` | **4,096 B** | 4,096 B | 通过 |
| 4,097 B | 失败 `os error 50` | 返回 `OK` | **4,096 B**（尾簇未共享） | 4,096 B | 通过 |
| 10,000 B | 失败 `os error 50` | 返回 `OK` | **8,192 B**（尾簇未共享） | 8,192 B | 通过 |
| 1 MiB + 123 B | 失败 `os error 50` | 返回 `OK` | **1,048,576 B**（尾簇未共享） | 1,048,576 B | 通过 |

### 3. 元数据、约束与全场景正确性汇总

- **元数据保持**：未调用任何时间戳保护时，`FileId`、`CreationTime`、`LastAccessTime`、`LastWriteTime`、`ChangeTime`、`FileAttributes (32)`、`DACL` 均 **100% 保持不变**；`FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX`（`Flags=0` 及 `DUPLICATE_EXTENTS_DATA_EX_SOURCE_ATOMIC=1`）均返回 `OK`。
- **属性约束**：`sparse -> normal` 返回 `os error 50`；`normal -> sparse` 成功并共享 256 KiB；`sparse -> sparse` 成功；Integrity `CRC64 -> NONE` 返回 `os error 50`。
- **引用上限**：同一 4 KiB 源物理簇（初始引用 1）成功克隆 **8,175 次**（总引用 **8,176**），第 8,176 次克隆失败并返回 **`os error 347` (`ERROR_BLOCK_TOO_MANY_REFERENCES`)**。
- **全场景矩阵**：
  - 跨路径不同文件名相同文件：成功共享；再次去重幂等无损坏，且 `vcn_range_already_shared` 准确识别已共享而不重复计入节省。
  - 跨偏移局部共享大文件（8 MiB 文件，源 `2~6 MiB` → 目标 `4~8 MiB`）：成功共享 `4,194,304 B`。
  - 局部修改 1 字节：仅被修改的 1 个 4 KiB 簇发生 COW 分裂，剩余 `4,190,208 B` 继续共享，源文件 SHA-256 不变。
  - 完整重写：共享归零，源文件不受影响。
  - 截断、重命名、删除源文件、删除目标文件：剩余副本 SHA-256 全部 100% 完好。
  - 批量小文件：500 对 4 KiB 文件全部成功共享，200 对 2 KiB 文件验证尾簇限制规则。

---

## 三、实验 2：并发安全、活写竞争与故障恢复

数据来源：[02_concurrency.json](../../benchmarks/results/dedup-research/02_concurrency.json)。

| 场景编号 | 实验内容 | 实测结果 | 结论 |
| --- | --- | --- | --- |
| C1 | 源与目标均以 `FILE_SHARE_READ (0x1)` 打开后，外部并发读/写/删/改名/原子替换 | 外部读=`true`；外部写/删/改名/原子替换**全部返回 `os error 32 (SHARING_VIOLATION)`** | 内核级彻底消除“内容校验 → 块克隆”之间的 TOCTOU 窗口。 |
| C2 | 反面复现：使用 `FILE_SHARE_READ\|WRITE\|DELETE (0x7)` 并在校验后、克隆前外部写入新内容 | **100% 复现静默数据丢失**：外部新写入内容被旧数据无声覆写 | 证明仅靠 `mtime` 检测或不独占写权的方案绝对不可接受。 |
| C3 | 活跃写者持续修改目标文件 800 ms，安全去重器并发尝试 `FILE_SHARE_READ` 介入 | 写者成功 232 次、**写者遭遇 95 次 `SHARING_VIOLATION`**；去重器遇忙跳过 8 次、内容不同跳过 57 次、安全克隆 118 次，0 数据损坏 | **关键工程结论**：即使去重器自身不损数据，在构建活跃期抢占 `FILE_SHARE_READ` 也会打断构建工具写入；**去重必须避开活跃构建期**。 |
| C4 | 8 个并发去重线程争抢去重同一组 20 个文件 | 成功克隆 239 次，遇忙安全跳过 521 次，0 死锁，全部 20 文件 SHA-256 完好 | 遇忙即跳过策略在多去重并发下天然无死锁且数据安全。 |
| C5 | 子进程分 16 段克隆 64 MiB 文件，完成 4 段（16 MiB）时父进程 `TerminateProcess` 强杀 | 目标文件 `16,777,216 B` 已共享、剩余段保持原物理簇，**重启后整文件 SHA-256 100% 完好** | 先校验一致再分段克隆天然具备崩溃无撕裂特性。 |

---

## 四、实验 3：Extent 碎片化与去重后 I/O 性能衰减

数据来源：[03_bench_io.json](../../benchmarks/results/dedup-research/03_bench_io.json)。测试对象为 32 MiB 文件，顺序读与随机 4 KiB 读均启用 `FILE_FLAG_NO_BUFFERING` 绕过系统页缓存，COW 写入测试为随机 256×4 KiB（1 MiB）修改并 `sync_all()`：

| 文件形态 | Extent 数量 | 顺序读吞吐 (MB/s) | 随机 4 KiB 读 (IOPS) | 1 MiB 随机 COW 写耗时 (ms) |
| --- | ---: | ---: | ---: | ---: |
| 连续独立基线（首读） | 1 | 612.3 | 9,582 | 14.27 |
| **方案 A：整文件克隆** | **4** | **1,887.1** | **10,458** | **17.61** |
| **方案 B：64 KiB 块跨源交错** | **512** | **1,195.6（-36.6%）** | **11,106** | **16.08** |
| **方案 B：4 KiB 块跨源交错** | **8,192** | **157.5（-91.7%，12× 衰减）** | **11,581** | **14.94** |

> 结论：整文件去重零性能退化；64 KiB 跨源块去重在极端完全交错下顺序读退化约 37%，在真实项目中因连续段合并远轻于极端交错；**4 KiB 块去重会导致极端顺序读暴跌 12 倍，不可采用**。

---

## 五、实验 4：真实多技术栈项目重复数据分析与端到端去重

数据来源：[04a](../../benchmarks/results/dedup-research/04a_stack_rust_huacnlee.json)、[04b](../../benchmarks/results/dedup-research/04b_stack_rust_official_cargo.json)、[05](../../benchmarks/results/dedup-research/05_stack_nsh_yug_git.json)、[06](../../benchmarks/results/dedup-research/06_stack_dotnet.json)、[07](../../benchmarks/results/dedup-research/07_stack_node.json)、[09](../../benchmarks/results/dedup-research/09_scheme_b_real_exec.json)。

### 1. 各技术栈 3 工作空间全量对比表（均模拟：1 基线 + 1 COW 派生增量/删缓存重建 + 1 独立构建）

| 技术栈场景 | 文件数 | 总逻辑大小 | 去重前有效物理 | 已物理共享 | 方案 A 净回收（实测执行） | 方案 B-64K 可新回收 | 方案 B-16K 可新回收 | 方案 B-4K 可新回收 | 方案 C 标准 CDC（ReFS 约束 / 理论） | 方案 C 对齐 4K CDC | 去重后构建验证 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| **Rust (官方 Cargo 1.97)** | 2,862 | 2,116.5 MiB | 1,823.0 MiB | 300.6 MiB | **97.2 MiB** (5.3%, 1.18 s) | **331.3 MiB** (1.59 s) | 362.0 MiB (1.73 s) | 396.2 MiB (5.23 s) | 204.5 / 991.5 MiB (失配 60.2%) | 346.9 MiB | 空跑 63.4 ms（去重前 94.4 ms），增量 2.57 s 正常 |
| **Rust (`huacnlee/cargo`)** | 279 | 102.2 MiB | 100.7 MiB | 2.0 MiB | **2.0 MiB** (2.0%, 79 ms) | 27.1 MiB | 28.7 MiB | 34.7 MiB | 26.8 / 38.7 MiB | 29.0 MiB | 空跑 189.5 ms，增量 2.65 s 正常 |
| **Rust+NSH (`YuG-Git` 扩展)** | 6,180 | 4,695.3 MiB | 3,540.7 MiB | 1,171.5 MiB | **223.4 MiB** (6.3%, 3.96 s) | **626.2 MiB** (2.87 s) | 667.6 MiB (5.88 s) | 711.8 MiB (12.85 s) | 362.8 / 1,993.1 MiB (失配 51.5%) | 649.3 MiB | 全部 SHA-256 完好，账本 0 字节误差 |
| **Rust+NSH (`YuG-Git` 18G×3)** | 38,865 | 53.39 GiB | 24.67 GiB | 11.69 GiB | **8.47 GiB** (34.3%, 224 文件) | — | — | — | — | — | 有效物理降至 **16.21 GiB**，峰值内存 32.4 MiB |
| **.NET (SDK 9 / net8)** | 232 | 4.50 MiB | 5.17 MiB | 0.004 MiB | **3.25 MiB** (63.0%, 20 ms) | 3.19 MiB (4 ms) | 3.25 MiB (4 ms) | 3.25 MiB (6 ms) | 3.09 / 3.31 MiB | 3.25 MiB | `dotnet build --no-restore` 716 ms 通过 |
| **Node.js / npm** | 960 | 78.39 MiB | 55.25 MiB | 25.64 MiB | **18.46 MiB** (33.4%, 64 ms) | 17.56 MiB | 18.17 MiB | 18.31 MiB | 17.87 / 19.70 MiB | 18.15 MiB | `vite build` 820 ms（去重前 886 ms）通过 |
| **Node.js / pnpm (同卷)** | 473 (+592 硬链接) | 26.70 MiB | 27.59 MiB | 0 MiB（已硬链接去重） | **0.41 MiB** (1.5%, 9 ms) | 0.25 MiB | 0.38 MiB | 0.43 MiB | 0.13 / 0.72 MiB | 0.41 MiB | pnpm 原生硬链接已复用 592 文件 |

### 2. 方案 B（64 KiB vs 16 KiB）真实端到端执行与碎片化实测（官方 Cargo 3 WS，[09_scheme_b_real_exec.json](../../benchmarks/results/dedup-research/09_scheme_b_real_exec.json)）

| 指标 | 方案 B：64 KiB 固定块（真实执行） | 方案 B：16 KiB 固定块（真实执行） |
| --- | ---: | ---: |
| 执行前有效物理占用 | 2,059.1 MiB (`2,159,140,864 B`) | 2,059.1 MiB (`2,159,149,056 B`) |
| 执行后有效物理占用 | **1,307.9 MiB** (`1,371,463,680 B`) | **1,160.8 MiB** (`1,217,150,976 B`) |
| **实测净释放物理空间** | **751.2 MiB（36.5%，方案 A 的 7.7×）** | **898.4 MiB（43.6%，方案 A 的 9.2×）** |
| 哈希 / 克隆 / 总耗时 | 1,638 ms / 575 ms / **2,213 ms** | 1,783 ms / 813 ms / **2,596 ms** |
| 合并后 `DeviceIoControl` 次数 / 错误数 | **1,651 次** / 0 错误 | 4,542 次 / 0 错误 |
| 块索引估算内存 / 进程峰值内存 | 1.22 MiB / **11.66 MiB** | 4.44 MiB / 19.78 MiB |
| Extent 分布变化（前 → 后） | 总数 `5,784 → 9,492`，均值 `1.79 → 2.67`，P95 `3 → 5`，**Max `66 → 589`** | 总数 `5,702 → 14,489`，均值 `1.76 → 3.92`，P95 `3 → 8`，**Max `19 → 1,274`** |
| 去重后构建与可执行产物校验 | 空跑 `59.8 ms`（前 `86.7 ms`），改代码增量 `3.19 s`，`yugfs.exe --version` 正常 | 空跑 `61.7 ms`（前 `73.4 ms`），改代码增量 `3.09 s`，`yugfs.exe --version` 正常 |

> 关键发现：`64 KiB` 在空间收益（751 MiB vs 898 MiB）、ioctl 次数（少 64%）、索引内存（省 72%）和碎片化控制（Max extent 仅 16K 的一半不到）上实现了最佳工程平衡。

### 3. 09 样本复现入口、参数与环境

- **原始资产保留**：[09_scheme_b_real_exec.json](../../benchmarks/results/dedup-research/09_scheme_b_real_exec.json) 保持原始 64 KiB / 16 KiB 两分支不改写。复算使用独立脚本 `python benchmarks/scripts/dedup_recompute.py [--branch 64k|16k]`（仅读原始 JSON），不依赖正式 CLI 或 schema。
- **环境**：Windows 11 家庭版 `10.0.22631`，ReFS 3.10，4 KiB 簇，卷 GUID `\\?\Volume{10b9196b-7de6-4229-90a7-20964d78bb40}\`；官方 Rust/Cargo `1.97.0-x86_64-pc-windows-msvc`，`yugfs-dedup-lab` release 可执行文件，CLI debug 版本 `yugfs 0.1.0 (build 0.1.0-c209ec66e778, commit unknown, profile debug, target x86_64-pc-windows-msvc)`，Python 3.14.6。
- **参数**：64 KiB 分支 `block=65536`，16 KiB 分支 `block=16384`；`dedup_lab analyze --blocks <block> --execute-b <block> --no-cdc --cdc-cutoff 8192 <run_dir>/run_<tag>/ws1 <run_dir>/run_<tag>/ws2 <run_dir>/run_<tag>/ws3`，方案 A 仅分析（`executed=false`），方案 B 对应块大小实际执行（`executed=true`）。
- **工作负载**：三个官方 Cargo 工作空间——`ws1` 从干净源码仓复制后改造 `fault.rs` 并离线全量构建；`ws2` 由 `ws1` 经同卷 COW `clone-tree` 派生，改造 `main.rs` 增量构建并删除自身 `target/debug/incremental` 后重建；`ws3` 独立复制，改造 `stats_cli.rs` 后全量构建，并记录去重前后空跑构建及一次增量构建耗时。基线仓库未保留当时的生成脚本，故新增可运行入口按上述记录负载重建并在全新目录输出新批次，明确不与原样本混为一份数据。
- **入口**（默认仅打印计划，`--execute` 才构建和写入；父目录必须已存在，拒绝覆盖已有目录）：
  `python benchmarks/scripts/dedup_repro_09.py --execute --block 65536 --sandbox-parent D:\YuG-Workspaces-Sparse\yugfs.volume\_dedup_exp_sandbox`

---

## 六、实验 5：多规模性能（1~20 工作空间）、增量索引与生命周期

数据来源：[08_scale_and_incremental.json](../../benchmarks/results/dedup-research/08_scale_and_incremental.json)。测试基准为官方 Rust/Cargo 1.97.0 构建的 `YuGAgentFS`（单工作空间逻辑约 900~990 MiB）；COW 组模拟每 4 个工作空间中有 1 个发生缓存清理重建，其余为 COW 增量开发。

### 1. 规模扩展对照表（1 / 3 / 5 / 10 / 20 工作空间）

| 规模 N | 模式 1：普通 Worktree 物理占用 | 模式 1 叠加方案 A 可省 | 模式 2：YuGFS COW 物理占用 | 模式 3：YuGFS COW + 方案 A 物理占用 | 方案 A 扫描 / 哈希 / 克隆耗时 | 方案 A CPU (用户+内核) | 峰值内存 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **1** | 688.0 MiB | 0.02 MiB | 769.3 MiB | 769.3 MiB | 378 / 53 / 0 ms | ~0 ms | 5.4 MiB |
| **3** | 2,401.5 MiB | 638.3 MiB | 1,619.1 MiB | 1,619.1 MiB | 313 / 4,484 / 0 ms | 391 ms | 7.6 MiB |
| **5** | 4,390.1 MiB | 1,720.4 MiB | 2,810.8 MiB | 2,715.6 MiB（若用 64K 块降至 **1,617.4 MiB**） | 186 / 3,369 / 0 ms | 1,125 ms | 9.1 MiB |
| **10** | 9,398.2 MiB | 4,425.6 MiB | 5,244.2 MiB | 5,053.7 MiB | 383 / 14,975 / 0 ms | 2,422 ms | 14.1 MiB |
| **20** | **19,378.2 MiB (18.92 GiB)** | **9,836.1 MiB (50.8%)** | **10,638.2 MiB (10.39 GiB)** | **10,504.5 MiB**（已释放 476.0 MiB + 刷盘延迟差） | 1,128 / 36,585 / 968 ms | 4,875 ms | 23.6 MiB |

> 在 `n = 5` 的 COW 场景中额外同步对比了三方案：方案 A 可新回收 `95.2 MiB`，**方案 B-64K 可新回收 `1,193.4 MiB`（12.5×）**，方案 B-16K 可新回收 `1,480.7 MiB`（15.5×），而标准 FastCDC 受 ReFS 对齐限制仅 `754.4 MiB`（相位失配 71,543 次）。

### 2. SQLite 持久化增量索引基准（20 工作空间 / 29,016 文件 / 22.93 GiB）

| 阶段 | 扫描文件数 | 缓存命中数 | 需哈希文件数 | 磁盘读哈希 I/O | 总耗时 | 相对冷扫加速比 | SQLite 索引文件大小 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Pass 1：冷启动全量建索引 | 29,016 | 0 | 19,518 | 22.93 GiB | **37,637 ms** | 1.0× | 6.19 MiB |
| Pass 2：零变更热扫描 | 29,016 | 19,518 (100%) | **0** | **0.00 MiB** | **674 ms** | **55.8×** | 6.19 MiB |
| Pass 3：2 空间增量编译（~1% 变化） | 29,407 | 18,382 | 1,504 | 1.71 GiB（-92.5%） | **1,792 ms** | **21.0×** | 6.21 MiB |

### 3. 长期多轮生命周期与删除验证（20 → 10 工作空间）

- 20 工作空间完成去重后，`ws20` 空跑 `cargo build --offline` 仅 **215.7 ms**，修改源码增量编译 **4.56 s** 正常通过。
- 执行二次去重后（幂等，仅补处理 72 KiB 新变文件），删除前 10 个工作空间：
  - 剩余 10 个工作空间逻辑大小 `9.07 GiB`，物理占用平滑回落至 **`5.61 GiB`**；
  - 平均 extents/file 保持 **`2.02`**（与去重前 `2.03` 一致，无碎片恶化）；
  - 剩余 `ws11` 执行 `cargo build --offline` 仅 **227.8 ms** 正常通过，验证跨工作空间删源/删目标后共享数据完全健康。
