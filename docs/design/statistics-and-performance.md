# Statistics 与性能实测设计

> 配套文档：[总体系统架构](architecture.md) · [存储引擎](storage-engine.md) · [受管工作卷](volume-manager.md) · [Phase 4 原始实测数据](../../benchmarks/results/phase4-formal/phase4_stacks_and_perf.json)

---

## 1. 统一 Statistics 架构（`crates/core/src/stats/`）

Statistics 作为观测能力贯穿 Storage Engine、Workspace Engine、Snapshot Engine 与 Volume Manager，**不引入常驻后台服务**，仅在操作执行或用户显式查询时按需采集。

### 1.1 默认轻量统计（`OperationStats`）
直接内嵌在工作空间创建/派生、Snapshot 创建与 `clone` 报告中，复用 `storage::Counts` 零额外磁盘扫描成本：
- **来源与策略**：`sourcePath`、`targetPath`、`workspaceId`、`requestedStrategy`、`actualStrategy`。
- **文件与字节分类**：`scannedFiles`、`counts`（`cloned`、`copied`、`mixed`、`empty`、`hardlinked`、`skipped`、`failed`、`logicalBytes`、`clonedBytes`、`writtenBytes`、`sparseHoleBytes`）。
- **分阶段耗时（`StageTimings`）**：`totalMs`、`scanMs`、`gitMs`、`storageMs`、`verifyMs`。
- **可解释性明细**：`skipReasons: Vec<ReasonCount>`（如敏感文件、外部链接、跟踪路径冲突）、`fallbackReasons: Vec<String>`。

### 1.2 深度物理簇分析（`DeepClusterStats`）
通过 `yugfs stats --deep` 或 `yugfs workspace stats <target> --deep` 按需触发（`crates/core/src/stats/deep.rs`）：
- **底层机制**：以只读句柄分页调用 Win32 `FSCTL_GET_RETRIEVAL_POINTERS`（`0x00090073`），收集目标文件映射的物理 LCN 区间。
- **准确度保障**：
  1. **硬链接去重**：按 `(volume_serial, file_id)` 去重，防止目录内硬链接重复计入物理占用（记录在 `hardlinkDedupedFiles`）。
  2. **按卷分别换算与区间扫描（Sweep Line）**：跨多个物理卷（簇大小可能不同）时，按各自物理卷的 `cluster_bytes` 分别合并 LCN 区间并换算字节后再汇总，避免误用首个卷的簇大小；精确计算 `uniquePhysicalClusterBytes`（统计范围内仅被单个文件引用，不代表全卷无其他引用）、`sharedPhysicalClusterBytes`（统计范围内被多个文件/工作空间共享）与 `dedupedTotalPhysicalBytes`（去重后总物理簇字节）。
  3. **未分配与延迟落盘显式分离**：对 `LCN < 0` 的区间（稀疏空洞或尚未刷盘的延迟分配）不崩溃、不静默丢弃，按各自卷簇大小显式计入 `unallocatedOrDelayedBytes` 并在 `caveats` 注明；稀疏文件天然节省的空间不归因于 YuGFS。
  4. **对照工作树测量完整性与排除项**：外部 Worktree 对照对比（`workspace stats --deep` / `workspace settle --deep`）同时跟踪目标侧与对照侧的读取失败数量与不可读对照工作树（`targetFailedCount`、`targetMeasurementComplete`、`peerFileCount`、`peerFailedCount`、`peerSkippedLinks`、`peerMeasurementComplete`、`excludedPeerCount`、`excludedItems`）；只要目标或任一对照工作树存在读取失败或未能纳入的条目，整体 `measurementComplete` 必为 `false` 并明确提示 `sharedWithPeersBytes` 可能被低估、`exclusivePhysicalClusterBytes` 可能被高估。
- **核心口径红线**：
  - **严禁将 `clonedBytes` 直接等同于净物理节省 `savedBytes`**；`clonedBytes` 仅表示块克隆请求量。
  - **严禁将指定测量范围内的 `exclusivePhysicalClusterBytes` 直接视为删除目标后必然释放的磁盘空间**：对照测量仅覆盖已测同卷对照工作树内的可读普通文件，范围外的 Baseline/Snapshot、同卷其他目录/仓库、未读条目及文件系统元数据仍可能引用相关物理簇，且稀疏 VHDX 宿主空间回收为异步行为；统计期间存在外部并发写入时不宣称获得原子时点结果。

### 1.3 全局汇总（`GlobalStats`）
`yugfs stats [--deep] [--repo <path>]` 按需聚合当前管理根与受管卷信息，输出：`workspaceCount`、`snapshotCount`、`baselineCount`、`totalWorkspaceLogicalBytes`、`totalClonedBytes`、`totalWrittenBytes`、`volumeFreeBytes`、`volumeUsedBytes`、`vhdxHostAllocatedBytes`、`vhdxHostFreeBytes`、`vhdxBloatRatio` 及可选 `deep`。

---

## 2. Phase 4 真机实测数据汇总（Windows 11 + ReFS，4 KiB 簇）

> 测试环境：受管 150 GiB ReFS 动态 VHDX（`4096 B` 簇），`cargo build --release --locked` 正式产物，原始 JSON 留存于 [phase4_core.json](../../benchmarks/results/phase4-formal/phase4_core.json) 与 [phase4_stacks_and_perf.json](../../benchmarks/results/phase4-formal/phase4_stacks_and_perf.json)。

### 2.1 多工作空间（1 / 3 / 5 / 10）真实物理存储收益（`stats --deep` 实测）

| 工作空间数量 | 逻辑总量（MiB） | 独占物理簇（MiB） | 共享物理簇（MiB） | 去重总物理簇（MiB） | 物理存储节省 | `stats --deep` 耗时（ms） |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 32.09 | 32.39 | 0.00 | 32.39 | 基线 | 135.5 |
| 3 | 96.27 | 0.39 | 32.00 | 32.39 | ~66.4% | 124.5 |
| 5 | 160.45 | 0.39 | 32.00 | 32.39 | ~79.8% | 143.2 |
| 10 | 320.91 | 0.39 | 32.00 | 32.39 | **~89.9%** | 192.5 |

- 实测结论：随着并行工作空间从 1 增至 10，未修改的大文件持续保持物理块共享，去重物理簇总量恒定 32.39 MiB；仅对其中 2 个工作空间修改部分文件后，未修改块仍保持共享。
- 宿主 VHDX 提示：删除全部临时工作空间后 ReFS 卷内空间恢复，但普通动态 VHDX 宿主分配量仍存在膨胀（`bloatRatio` 5.58x），需按需使用 `volume compact-preflight` 与离线 `Optimize-VHD` 回收，或使用物理 Dev Drive。

### 2.2 受控 I/O 对照实验（32 MiB 文件，同卷交错 3 轮）

测量条件：同一 ReFS 卷交错顺序执行 3 轮，热页缓存（未强制清空 OS 页缓存），所有写操作均含 `flush + fsync`。

| I/O 操作 | 普通文件 中位数（区间）ms | ReFS COW 文件 中位数（区间）ms | 说明 |
|---|---:|---:|---|
| 顺序读 | 19.80（19.62–20.38） | 24.37（24.04–25.16） | ReFS COW 读路径存在轻度固有开销 |
| 随机读 | 9.17（8.94–10.25） | 6.90（5.24–7.31） | 无退化 |
| 首次局部写 | 27.11（26.04–27.44） | 26.43（20.52–34.55） | 区间重叠，无显著退化 |
| 重复局部写 | 4.06（3.77–4.67） | 7.45（4.69–24.10） | 绝对值差 ~3.4 ms |
| 整体覆盖 | 42.18（37.45–45.22） | 41.08（37.15–42.65） | 区间高度重叠 |
| 截断重写 | 45.72（45.01–55.17） | 51.26（46.96–53.71） | 区间重叠 |

### 2.3 外部工具透明兼容性实测汇总

| 场景 | 正确性 | 实测关键指标与说明 |
|---|---|---|
| **官方 Cargo（1.96.0）** | PASS | 派生 608–655 ms（克隆 1.46 MiB），并行 `cargo run` 170 ms，独立输出，删 A 后 B 正常 |
| **`huacnlee/cargo`（0.103.0-6）** | PASS | 原生 Worktree `run` 108.4 ms vs COW Worktree 172.5 ms，未触碰全局缓存 |
| **`sccache`（0.21.0）** | PASS | 局部 `RUSTC_WRAPPER=sccache` 透明共存，COW 空间运行 334.9 ms |
| **NSH 受控副本（`af51d36`）** | PASS | 冷构建 75.06 s → 派生 1.35 s（克隆 1.27 GiB）→ 派生空间构建 **7.46 s**，4 个产物 SHA-256 100% 一致 |
| **.NET 7 / .NET 8** | 部分验证 | 本机安装 SDK `9.0.306`/`10.0.100`/`11.0.100`（无原生 .NET 7/8 SDK），仅以高版本 SDK + Runtime `7.0.20`/`8.0.29` 验证；实测继承 `project.assets.json` 含源绝对路径，经原生 `dotnet restore` 后并行 `build`/`test` 通过；原生 .NET 7/8 SDK 兼容待对应环境补充 |
| **npm（11.16.0）** | PASS | 派生 648.9 ms 后直接 `npm run build` 通过 |
| **pnpm（10.11.0）** | PASS | `--inherit-ignored safe` 正确拒绝指向外部 store 的硬链接（`UNSUPPORTED_FILE`）；默认 `--ref` 派生后原生 `pnpm install --offline` 558.6 ms 透明共存 |
| **未知技术栈 / 普通非 Git 目录** | PASS | 无配置无 Baseline，派生 84.1 ms（克隆 4 MiB），敏感文件自动过滤，`stats --deep` 43.9 ms |

---

## 3. 重构后稳定性交错对照实验（YuG-Git `native/core` 真实工程）

> 实验脚本：[stability.py](../../benchmarks/scripts/stability.py) · [stability_extra.py](../../benchmarks/scripts/stability_extra.py)  
> 原始数据：[stability-3/rows.jsonl](../../benchmarks/results/stability-3/rows.jsonl)（n=1, 3） · [stability-extra/rows.jsonl](../../benchmarks/results/stability-extra/rows.jsonl)（n=5, 10 与 `huacnlee/cargo` 对照，含 Win32 Job Object CPU/内存/磁盘 IO 采样）  
> 固定条件：YuG-Git 隔离克隆副本（Commit `af51d362a49303d2afeee24e391f9751043af26d`），官方 Rust `1.97.0-x86_64-pc-windows-msvc`，构建命令 `cargo build -j 2 --locked --offline --manifest-path native/core/Cargo.toml`，受管 ReFS 卷（4 KiB 簇），各模式交错轮换执行 3 轮取中位数。

### 3.1 官方 Cargo 多工作空间规模扩展（n = 1 / 3 / 5 / 10，各 3 轮交错中位数）

| 规模 (n) | 模式 | 创建 (s) | 首次并发构建 (s) | 无修改 (s) | 增量 (s) | 移除 (s) | 首次 CPU 总计 (s) | 峰值内存 (MiB) | 磁盘读/写 (MiB) | 宿主 VHDX 增长 (MiB) | 块克隆 (MiB) |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | `native` | 0.09 | 15.04 | 0.08 | 0.73 | 0.13 | — | — | — | +160.0 | 0.0 |
| 1 | `default` | 0.37 | 14.43 | 0.07 | 0.64 | 0.48 | — | — | — | +128.0 | 0.0 |
| 1 | `inherit` | 1.47 | **5.92** | 0.06 | 0.65 | 0.36 | — | — | — | **+64.0** | 238.0 |
| 1 | `copy` | 0.32 | 5.97 | 0.07 | 0.66 | 0.13 | — | — | — | +288.0 | 0.0 |
| 3 | `native` | 0.27 | 21.01 | 0.12 | 1.25 | 0.60 | — | — | — | +1280.0 | 0.0 |
| 3 | `default` | 1.21 | 31.29 | 0.18 | 1.50 | 1.99 | — | — | — | +1280.0 | 0.0 |
| 3 | `inherit` | 6.56 | **8.32** | 0.12 | 1.56 | 1.36 | — | — | — | **+768.0** | 713.9 |
| 3 | `copy` | 2.25 | 9.25 | 0.12 | 1.39 | 0.67 | — | — | — | +1984.0 | 0.0 |
| 5 | `native` | 0.59 | 30.83 | 0.16 | 2.08 | 1.05 | 124.7 | 2301.6 | 503.2 / 1419.6 | +2464.0 | 0.0 |
| 5 | `default` | 2.24 | 29.47 | 0.16 | 3.71 | 9.18 | 131.4 | 2307.4 | 447.4 / 1419.6 | +2496.0 | 0.0 |
| 5 | `inherit` | 6.92 | **11.86** | 0.54 | 4.22 | 9.14 | **26.3** | **2043.2** | **25.5 / 785.7** | **+1632.0** | 1190.0 |
| 5 | `copy` | 9.93 | 13.89 | 0.17 | 3.62 | 0.95 | 37.7 | 2063.2 | 25.5 / 785.7 | +3648.0 | 0.0 |
| 10 | `native` | 1.01 | 56.15 | 0.43 | 6.89 | 1.73 | 583.8 | 4584.7 | 462.7 / 2839.2 | +5024.0 | 0.0 |
| 10 | `default` | 5.44 | 53.68 | 0.62 | 6.08 | 22.57 | 564.0 | 4620.0 | 486.7 / 2839.2 | +5184.0 | 0.0 |
| 10 | `inherit` | 15.55 | **21.13** | 0.32 | 5.75 | 23.07 | **171.0** | **4044.0** | **51.1 / 1571.4** | **+3360.0** | 2380.0 |
| 10 | `copy` | 13.33 | 23.79 | 0.40 | 7.77 | 1.54 | 175.7 | 3964.1 | 51.1 / 1571.4 | +8128.0 | 0.0 |

### 3.2 `huacnlee/cargo` 单独运行 vs 叠加 YuGFS 交错对照（不触碰全局缓存，各 3 轮中位数）

| 规模 (n) | 模式 | 创建 (s) | 首次构建 (s) | 无修改 (s) | 增量 (s) | 移除 (s) | CPU 总计 (s) | 峰值内存 (MiB) | 磁盘读/写 (MiB) |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | `native`（单独运行） | 0.11 | 1.08 | 0.19 | 0.96 | 0.06 | 0.2 | 275.9 | 6.5 / 61.6 |
| 1 | `default`（叠加 YuGFS） | 0.49 | 0.96 | 0.15 | 0.96 | 1.29 | 0.2 | 275.2 | 6.5 / 61.6 |
| 3 | `native`（单独运行） | 0.34 | 0.27 | 0.26 | 0.25 | 0.21 | 0.2 | 56.5 | 17.1 / 0.0 |
| 3 | `default`（叠加 YuGFS） | 1.55 | 0.24 | 0.26 | 0.26 | 5.40 | 0.1 | 56.1 | 17.1 / 0.0 |

- **关键结论**：
  1. `default` 模式未继承 `target/` 时，`clonedBytes = 0`，`actualMode = "standard"`，如实反映未发生块克隆；
  2. `inherit` 模式在 `n=10` 并发下，首次并发构建耗时比 `native` 缩短 **62.4%**（21.13s vs 56.15s）、总 CPU 时间降低 **70.7%**、磁盘写降低 **44.7%**，宿主 VHDX 增长比 `copy` 降低 **58.7%**（3360 MiB vs 8128 MiB）；
  3. `huacnlee/cargo` 叠加 YuGFS 后，构建耗时、CPU、峰值内存与磁盘读写量与原生 Worktree 几乎一致，证明不干扰其全局缓存命中；
  4. **历史开销根因（优化前）**：此前 `workspace remove --force` 在 `n=5/10` 时耗时（9.1s / 23.1s）呈 O(N²) 增长，经定位主要来自每次删除前全量巡检所有兄弟工作空间（O(N²) 次 `git status --ignored=matching` 与构建锁扫描）、`remove_tree_verified` 双遍全树遍历（先清只读再删除）以及串行逐文件多次元数据查询。

### 3.3 稳定性收尾与性能优化后实测回归（2026-12-25，Release 构建 + 隔离稀疏 ReFS VHDX）

> 原始数据：[report-verify-b5dbf472.json](../../benchmarks/results/stabilization-perf/report-verify-b5dbf472.json)
> 测试条件：隔离 52 GiB 稀疏 ReFS VHDX（独立 `YUGFS_HOME`，未触碰已有工作卷），13-crate 隔离 Rust 仓库（`target/` 含 810 文件 / 55.6 MiB），正式 Release `yugfs.exe`，官方 Rust `1.96.0`（`cargo build -j 2 --offline`）。

| 规模 (n) | 模式 | 创建 (s) | 首次并发构建 (s) | 移除 (s) | 单工作空间平均移除 (s) | 块克隆 (MiB) |
|---:|---|---:|---:|---:|---:|---:|
| 1 | `native` | 0.060 | 0.885 | 0.038 | 0.038 | 0.0 |
| 1 | `default` | 0.200 | 0.734 | **0.134** | 0.134 | 0.0 |
| 1 | `inherit` | 0.803 | 1.044 | **0.196** | 0.196 | 53.1 |
| 3 | `native` | 0.180 | 1.206 | 0.194 | 0.065 | 0.0 |
| 3 | `default` | 0.732 | 1.115 | **0.544** | 0.181 | 0.0 |
| 3 | `inherit` | 2.376 | 1.265 | **0.683** | 0.228 | 159.2 |
| 5 | `native` | 0.274 | 1.338 | 0.192 | 0.038 | 0.0 |
| 5 | `default` | 1.356 | 1.361 | **1.032** | 0.206 | 0.0 |
| 5 | `inherit` | 3.944 | 1.229 | **1.244** | 0.249 | 265.3 |
| 10 | `native` | 0.535 | 1.910 | 0.597 | 0.060 | 0.0 |
| 10 | `default` | 3.080 | 2.384 | **2.087** | **0.209** | 0.0 |
| 10 | `inherit` | 8.135 | 2.025 | **2.622** | **0.262** | **530.6** |

- **优化实效与对比**：
  1. **删除性能消除 O(N²) 崩塌**：通过轻量 JSON 单目标定位（O(1)）、复用 `list_worktrees` 与预检状态、`clear_dir_verified` 单遍复缓冲 + `FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE` + 有界并发安全删树，`n=10` 删除耗时从优化前 `22.57s / 23.07s`（单工作空间 2.31s）降至 **`2.09s / 2.62s`**（单工作空间稳定 **0.21s–0.26s**，完全线性扩展，提速约 **8.8x–11x**，安全校验零妥协）。
  2. **创建性能优化**：通过合并 `git rev-parse`、跳过 `Paths` 继承下的冗余 `git status --ignored=matching`、批量父目录句柄锚定缓存（`src_dir_cache`/`dst_dir_cache`）及基于 `FileIdExtdDirectoryInfo` 的零文件句柄指纹扫描，`n=10` 规模创建耗时呈严格线性扩展（`default` `3.08s`、`inherit` `8.14s` 并真实块克隆 `530.6 MiB`）。
  3. **外部工具透明兼容验证**：同隔离 ReFS 卷上验证官方 Cargo、`huacnlee/cargo`（首次 `1.632s`、无修改复编 `0.344s`、可执行输出一致）与 `sccache`（局部子进程 `RUSTC_WRAPPER`，16 次编译请求正常完成），未修改任何外部工具全局配置或环境变量。
  4. **稀疏 VHDX 在线自动回收**：详见 [online-reclaim.md](../experiments/online-reclaim.md)——三轮 512 MiB 写入删除后，默认稀疏卷在读写挂载状态下每轮 25 秒内自动归还 ~479–480 MiB 宿主空间（最终宿主分配 `171.0 MiB` vs 普通动态 VHDX `2116.0 MiB`），且 64 MiB 共享 COW 数据块 100% 完好。
