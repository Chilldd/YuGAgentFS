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
- **核心口径红线**：**严禁将 `clonedBytes` 直接等同于净物理节省 `savedBytes`**；`clonedBytes` 仅表示块克隆请求量，数据簇去重也不等同于宿主 VHDX 实际磁盘节省，删除某个工作空间不一定释放其逻辑大小对应的宿主物理空间；统计期间存在外部并发写入时不宣称获得原子时点结果。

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

> 实验脚本：[benchmarks/scripts/stability.py](../../benchmarks/scripts/stability.py) · 原始数据：[benchmarks/results/stability-3/rows.jsonl](../../benchmarks/results/stability-3/rows.jsonl)  
> 固定条件：YuG-Git 隔离克隆副本（Commit `af51d362a49303d2afeee24e391f9751043af26d`），官方 Rust `1.97.0-x86_64-pc-windows-msvc`，构建命令 `cargo build -j 2 --locked --offline --manifest-path native/core/Cargo.toml`，受管 ReFS 卷（4 KiB 簇），4 种模式交错轮换执行 3 轮取中位数。

| 规模 (n) | 模式 | 完成轮数 | 创建耗时 (s) | 首次并发构建 (s) | 无修改构建 (s) | 增量构建 (s) | 移除耗时 (s) | 宿主 VHDX 增长 (MiB) | 块克隆总量 (MiB) |
|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | `native`（原生 Worktree） | 3 | 0.09 | 15.04 | 0.08 | 0.73 | 0.13 | +160.0 | 0.0 |
| 1 | `default`（默认 Lightweight，无继承） | 3 | 0.37 | 14.43 | 0.07 | 0.64 | 0.48 | +128.0 | 0.0 |
| 1 | `inherit`（`--inherit native/core/target`） | 3 | 1.47 | **5.92** | 0.06 | 0.65 | 0.36 | **+64.0** | 238.0 |
| 1 | `copy`（物理复制 `target/`） | 3 | 0.32 | 5.97 | 0.07 | 0.66 | 0.13 | +288.0 | 0.0 |
| 3 | `native`（原生 Worktree） | 3 | 0.27 | 21.01 | 0.12 | 1.25 | 0.60 | +1280.0 | 0.0 |
| 3 | `default`（默认 Lightweight，无继承） | 3 | 1.21 | 31.29 | 0.18 | 1.50 | 1.99 | +1280.0 | 0.0 |
| 3 | `inherit`（`--inherit native/core/target`） | 3 | 6.56 | **8.32** | 0.12 | 1.56 | 1.36 | **+768.0** | 713.9 |
| 3 | `copy`（物理复制 `target/`） | 3 | 2.25 | 9.25 | 0.12 | 1.39 | 0.67 | +1984.0 | 0.0 |

- **关键结论**：
  1. `default` 模式未继承 `target/` 时，`clonedBytes = 0`，`actualMode = "standard"`，如实反映未发生块克隆；
  2. `inherit` 模式在 `n=3` 并发下，首次并发构建耗时比 `native` 缩短 **60.4%**（8.32s vs 21.01s），宿主 VHDX 增长比 `copy` 降低 **61.3%**（768 MiB vs 1984 MiB）；
  3. `inherit` 模式的创建阶段耗时（6.56s vs `copy` 2.25s）主要来自来源稳定性指纹、递归安全过滤与逐文件块克隆/发布开销；无修改构建与增量构建阶段各模式接近。
  4. **未完成项声明**：`n=5` 仅完成 `native` 1 轮（create 0.43s、首次构建 27.08s、无修改 0.17s、增量 1.79s），`n=5` 其余模式与 `n=10` 尚未执行完毕，不计入中位数结论。
