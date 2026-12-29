# YuGFS 主动内容去重技术调研报告

> **范围与状态**：本研究基于 LayerFS v2.0.1 官方源码与文档、Microsoft ReFS 官方文档与 Win32 API 规范，以及在 Windows 11 (Build 22631) ReFS 3.10（4 KiB 簇）受管卷上完成的 9 组独立 PoC 实验（原始数据见 [benchmarks/results/dedup-research](../../benchmarks/results/dedup-research/)，配套实验详解见 [active-deduplication-experiments.md](active-deduplication-experiments.md)）。本次研究仅在隔离目录构建独立 PoC，**未合入 YuGFS 正式运行路径**。

---

## 一、背景、核心目标与设计约束

YuGFS 当前基于 Windows ReFS Block Cloning（`FSCTL_DUPLICATE_EXTENTS_TO_FILE`）提供轻量化工作空间与不可变 Baseline。该机制只在显式执行克隆操作（如 `yugfs workspace create --mode lightweight`、`yugfs baseline apply`、`yugfs clone`）时建立物理块共享关系。在多 Agent 长期并行开发中，以下场景会导致重复数据重新堆积：

1. 多个工作空间独立构建或独立安装依赖（如普通 Worktree 独立 `npm ci`、`dotnet build`、官方 Cargo 独立编译）。
2. 原先通过 COW 共享的缓存或构建产物因清理、重建、切换构建参数而被重新生成，旧的物理块共享关系断裂。
3. 同一项目多工作空间内的未改依赖库（如 `.dll`、`.rmeta`、`.rlib`、工具链包）在内容上完全一致或大部分数据块一致，但物理上分散在不同 LCN 上。

**硬性约束**：
- 保留原生 Windows ReFS 文件系统架构，**不引入虚拟文件系统（FUSE/ProjFS）、文件系统微过滤驱动或常驻代理服务**。
- **不改变正常文件读写路径**，不破坏独立文件的 COW 语义，不使用硬链接替代 COW。
- 不干扰 `cargo`、`huacnlee/cargo`、`sccache`、`dotnet`/NuGet、`npm`、`pnpm` 等现有构建与缓存工具的有效性判断。
- 所有结论严格区分**已实测事实**、**理论推算**和**未验证假设**。

---

## 二、LayerFS（v2.0.1）存储机制深度调研

基于 `Ephemeral-AI-Lab/layerfs`（版本 `v2.0.1`，主分支 commit `758be6adea3a429867da325bf6fa296a9499a3b2`）官方架构文档与 Rust 源码，拆解其核心存储与去重设计：

### 1. CAS 数据组织与索引方式

- **规范对象与身份标识（`layerfs-content/src/object/id.rs`）**：
  - 所有文件、目录树（Tree）、数据块（Chunk）、提交（Commit）均为不可变规范对象，封装统一信封格式：
    ```text
    ["LFSO" (4B)] [kind=0x01 (1B)] [payload_len u32 BE] [value_len u32 BE] [value]
    ObjectId = BLAKE3("layerfs/object/v2\0" || canonical_bytes)  // 32 字节
    ```
  - 通过流式哈希（`ObjectId::stream()`）在扫描内容的同时计算 ID，无需在内存中保留整文件副本。
- **全局不可变 Pack 与数据库索引（`layerfs-storage`, `layerfs-persistence`）**：
  - 物理存储并非直接映射宿主机单文件，而是按角色分流至 `Ordinary`（树与元数据，支持 raw/zstd level 1）、`Chunk`（块载荷）、`WholeFile`（小文件紧缩打包，256 KiB Pack）、`Singleton`（超大整文件）四条打包通道（`LFPACK\0\0` 帧格式）。
  - 所有项目共享一个全局 Store（SQLite 单文件或 PostgreSQL schema），通过 `object_location`（只插不改，首次发布胜出）记录 `ObjectId -> (pack_id, offset)` 索引。
  - 在 `layerfs-storage/encoding/` 中进一步提供 **Delta Encoding**：与 CAS、CDC 分工明确——**CDC 切块，CAS 识别完全相同的规范对象，Delta Encoding 对相似但不同的对象以已有基对象做前缀/Zstd 差分编码（最大依赖深度：整文件默认 16，Chunk 默认 8）**。

### 2. CDC 分块算法、块大小与文件映射

- **按文件大小分层表示（`layerfs-content/src/policy.rs`）**：
  - `len == 0`：`Empty`（空 extent 叶节点）。
  - `1 <= len < cutoff`：`WholeFile` 单对象存储（默认阈值 `DEFAULT_SMALL_FILE_THRESHOLD_BYTES = 131_072`，即 **128 KiB**，允许配置为 128 KiB ~ 1 MiB 的 2 的幂）。
  - `len >= cutoff`：`Chunked`（`FileState` 指向一棵覆盖 `Chunk` 对象的 B+tree 映射树，支持按范围局部编辑与拼接，类似 Rope/Extent Tree）。
- **冻结参数 FastCDC（`layerfs-content/src/file/cdc.rs`）**：
  - 算法：双字节步进滚动 **Gear 哈希**（frozen profile，改动任何参数都会改变全部 ObjectId）。
  - 块大小参数：`MINIMUM_CHUNK_BYTES = 8_192`（8 KiB），`TARGET_CHUNK_BYTES = 16_384`（16 KiB），`MAXIMUM_CHUNK_BYTES = 32_768`（32 KiB），`NORMALIZATION_SHIFT = 2`。
  - 两级掩码：块长度在 `8 KiB ~ 16 KiB` 区间使用更严格的 `SMALL_MASK = 0x0000_d903_0353_7000`（减少过早切分），在 `16 KiB ~ 32 KiB` 使用较宽松的 `LARGE_MASK = 0x0000_d901_0353_0000`（加速命中），达 `32 KiB` 强制切分。
  - 全零优化：`construct_runs` 对全零区间采用固定 `32 KiB` 周期复用零块和映射子树，避免逐字节扫描大稀疏空洞。

### 3. COW、覆盖层、去重时机、并发控制与数据回收

- **覆盖层与 COW（`layerfs-overlay`, `layerfs-vfs`, `layerfs-fuse`, `layerfs-nfs`）**：
  - 每个挂载的 Workspace 拥有独立的临时 SQLite Overlay 文件，记录变更的路径名、inode、已写入字节与操作日志。
  - 宿主机进程通过内核 **FUSE** 或本地回环 **NFSv3** 访问工作空间，未修改数据读自全局只读 Store，修改数据写入 Workspace 私有 Overlay。
  - **Windows 支持现状（`docs/install/windows-wsl2.md`）**：LayerFS 代码包含 `#![cfg(unix)]`，**目前不支持原生 Windows**，在 Windows 上必须运行于 WSL2 Linux 内核 FUSE 环境中。
- **去重时机与性能成本（`docs/architecture/engine/commit/README.md`）**：
  - 去重**不在实时 `write()` 路径同步发生**，而是在显式 `Commit`（或 `Project Init`）阶段执行：先将 Overlay 封存为只读代际 `G` 并打开新代际 `G+1`（若启用 writeback 需先 drain `fsync`），后台构造线程池（最多 4 线程）流式分块并计算 BLAKE3，分批（512 对象或 4 MiB）调用 `locate` 查重——**已存在且角色和长度一致的对象直接复用且不回读校验**，仅将新对象写入新 Pack。
- **并发控制与一致性**：
  - 全局 Store 采用**单写者准入队列（one writer at a time）**；分支头更新在数据库事务内通过 **Compare-and-Swap（CAS）** 实现，若并发移动则触发树级合并（Merge）或冲突拒绝。
  - Workspace Overlay 由单锁序列化短作业保护。
- **数据回收（GC）**：
  - 正常写入为只追加（append-only），不原地覆盖或删除对象；回收依赖显式 GC 协议（`gc_intent` 表、`epoch_lock`、`advisory_holder` 进程身份追踪）确保不误删活跃挂载或进行中提交引用的对象。

### 4. 对 YuGFS 的适用性判定

| LayerFS 机制 | 能否用于 YuGFS | 原因分析 |
| --- | --- | --- |
| **冷路径/提交后异步去重**（不拦截热 `write()`） | **高度适合** | 与 YuGFS“不改变正常文件读写路径、不驻留驱动”的目标天然契合；可在空闲/任务结束后按需扫描。 |
| **小文件阈值免分块（WholeFile 优先）** | **高度适合** | 小文件分块索引元数据开销远大于收益；YuGFS 在 ReFS 4 KiB 簇约束下更应过滤 `< 4 KiB` 文件并优先整文件去重。 |
| **流式分批哈希 + 仅处理变更集** | **高度适合** | 控制内存占用（实测 20 工作空间峰值常驻内存 < 35 MiB），避免全量重复计算。 |
| **全局 CAS Pack 存储 + FUSE/NFS 虚拟挂载** | **不适合（架构冲突）** | 依赖自定义虚拟文件系统和常驻 daemon，违背 YuGFS“原生 ReFS 读写、零常驻代理”的红线，且 Windows 原生不支持 FUSE。 |
| **基于任意字节偏移的 FastCDC + Delta Encoding** | **不适合（ReFS 物理不兼容）** | ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 强制要求源与目标偏移均 4 KiB 簇对齐；实验证明字节移位会导致 50%~60%+ 的 CDC 命中块因相位失配无法块克隆，且 ReFS 无法表示压缩/差分对象。 |
| **仅凭哈希碰撞复用而不回读校验** | **不适合（原生文件可变）** | LayerFS Store 对象天生不可变；YuGFS 面对的是随时可能被用户或构建工具原地改写的普通原生文件，必须在持独占写共享句柄下核验内容一致后再克隆。 |

---

## 三、ReFS 主动去重可行性与 Win32 API 核验

对照 Microsoft Learn 官方文档（*Block cloning on ReFS*、`FSCTL_DUPLICATE_EXTENTS_TO_FILE`、*ReFS overview*），并在本机 **Windows 11 家庭版 10.0.22631 (23H2) + ReFS 3.10（4 KiB 簇）** 上通过 `yugfs-dedup-lab probe-refs` 与专项探针完成实测，结论如下：

### 1. 核心能力与边界实测结果汇总（`01_probe_refs.json`, `01b_reclaim_timeline.json`）

| 验证项 | 官方文档描述 | 本机 ReFS 3.10 实测结论（已验证事实） | 对主动去重设计的工程意义 |
| --- | --- | --- | --- |
| **已有独立文件原地块克隆** | 支持对同卷两个已存在文件调用 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` | **可行**：两个独立 64 MiB/128 MiB 文件，直接打开已有目标文件（无需删除重建）执行块克隆，物理 LCN 立即 100% 重合，内容 SHA-256 完全一致。 | **可原地去重**，无需临时文件替换，天然保留路径、硬链接关系与文件标识。 |
| **旧物理块释放与时机** | 重映射后不再引用的物理簇会被释放 | **异步延迟释放**：128 MiB 原地去重后，T=0s~8s `GetDiskFreeSpaceExW` 几乎无变化；**T=+12.0s 时 ReFS 后台 Checkpoint 完成，卷可用空间瞬间回升 `+158.27 MiB`**（128 MiB 数据 + 关联预留）。随后删除共享副本不再额外释放空间。 | 1. 物理空间确实能够被真实回收。<br>2. 不可在去重后几百毫秒内用 `GetDiskFreeSpaceExW` 判定去重失败，统计应以 `FSCTL_GET_RETRIEVAL_POINTERS` 物理簇账本为准。 |
| **`FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX`** | 增强版 API，支持 `DUPLICATE_EXTENTS_DATA_EX_SOURCE_ATOMIC` 原子标志 | **可用**：在 Windows 11 22631 ReFS 3.10 上，`Flags=0` 与 `Flags=SOURCE_ATOMIC (1)` 均返回成功。 | 可用于保障多段克隆中单次源端读取的原子性（仍需配合严格文件共享模式防写并发）。 |
| **FileId / 时间戳 / ACL / 属性** | 文档未明确说明时间戳是否变化 | **全部保持不变**：即使不额外冻结时间戳，执行 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 后目标文件的 `128-bit FileId`、`CreationTime`、`LastAccessTime`、`LastWriteTime`、`ChangeTime`、`FileAttributes` 和 `DACL` 均 **100% 保持不变**；调用 `FILE_BASIC_INFO(-1)` 冻结同样安全兼容。 | **零干扰构建工具缓存判断**：Cargo、MSBuild、Make、Vite 依赖的 `mtime`/文件大小/FileId 完全不受破坏（已在多技术栈去重后空跑编译中实测验证）。 |
| **簇对齐与非对齐文件尾部** | 源与目标区间的起止必须位于簇边界，且不超过目标 EOF | **关键实测发现**：<br>1. 传入非对齐精确长度（如 4097B, 512B）→ 报错 `ERROR_NOT_SUPPORTED (os error 50)`。<br>2. 传入向上取整簇长度 `round_up(size, 4096)` → **API 返回成功 (`OK`)，但内核静默只共享前 `floor(size/4096)*4096` 字节，非对齐尾簇仍保留各自独立 LCN！**<br>3. 所有 `< 4096 B` 小文件（即使落盘占 1 物理簇），调用 `round_up=4096` 返回 `OK` 但**实际共享 0 字节**。 | 1. **`< 4 KiB` 小文件在 ReFS 3.10 上物理不可去重**，扫描阶段应直接过滤。<br>2. 不可仅凭 `DeviceIoControl` 返回 `OK` 虚报尾部或小文件已节省空间。<br>3. 去重长度应显式取 `floor(len / cluster) * cluster`。 |
| **延迟分配（`LCN = -1`）** | 新写文件在刷盘前可能无物理 LCN | **实测确认**：刚编译完成的 Rust `target` 中高达 165~305 MiB 文件处于 `LCN = -1` 延迟分配态。若按 `physical_ranges` 为空跳过文件，会漏掉刚生成的重复文件。 | 扫描与统计必须把非稀疏文件的 `LCN = -1` 视为“待落盘独立物理簇”，不可误判为已共享或零占用。 |
| **Sparse / Integrity 限制** | 源为稀疏则目标也须稀疏；Integrity Streams 设置必须一致 | **完全吻合文档**：<br>`sparse -> normal` 失败 (`os error 50`)；`normal -> sparse` **成功**；`sparse -> sparse` **成功**；`CRC64 -> NONE` 失败 (`os error 50`)。 | 去重选主本时应优先选**非稀疏文件**作为源（`normal` 可向 `normal` 和 `sparse` 双向兼容），且须校验 Integrity 配置一致。 |
| **共享引用计数上限** | 官方文档标注最大 8175 | **精确实测**：源文件初始 1 引用 + 成功克隆 **8175 次**（总引用 = **8176**）；第 8176 次克隆失败，返回 `os error 347` (`ERROR_BLOCK_TOO_MANY_REFERENCES`)。 | 在极大集群（>8000 相同块）下需支持遇 `os error 347` 时自动切换新主本（新桶），对 1~100 工作空间规模几乎不会触顶。 |
| **COW 独立性与后置操作** | 写入共享区触发 allocate-on-write | **全部通过**：跨偏移局部共享 4 MiB 后修改 1 字节，仅该 4 KiB 簇分裂（保持 4,190,208 B 共享）；整文件重写、截断、重命名、删源、删目标均 100% 独立互不影响。 | 完全维持独立文件的 COW 语义。 |

### 2. Windows 原生数据去重与本方案的关系

调研 Microsoft 文档与本机核验发现，Windows 存在两代原生去重机制，但**均不能替代 YuGFS 面向开发机的跨工作空间去重**：

1. **传统 Data Deduplication（`Dedup` 角色 / `Get-DedupVolume`）**：仅限 Windows Server 角色，依赖后台 Chunk Store 和重解析点（`IO_REPARSE_TAG_DEDUP`），改写正常文件打开语义，**Windows 10/11 客户端均不可用**。
2. **新版 ReFS 原生去重与压缩（`Enable-ReFSDedup`）**：引入于 Windows Server 2025 及部分 Windows 11 24H2+ 环境，底层同样依赖 ReFS Block Cloning/参考计数。但在本机 **Windows 11 家庭版 22631 (23H2)** 上实测 `Get-Command *ReFSDedup*` **完全不存在**（仅有 `Get-DedupProperties`）；且官方与社区记录指出启用卷级 ReFS 原生去重可能与外部块克隆工具产生交互冲突、引入不受控的后台系统服务 CPU/内存占用，且无法按工作空间/项目粒度精准控制与避开活跃构建期。
3. **结论**：目前**不存在**比 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` / `FSCTL_DUPLICATE_EXTENTS_TO_FILE_EX` 更适合 YuGFS 客户端全版本 Windows 11（含 22H2/23H2/24H2 家庭版与专业版）的原生去重 API。

---

## 四、三种候选方案对比研究

基于独立 PoC 工具 `yugfs-dedup-lab` 在 4 类真实技术栈和 5 个规模层级上的实测数据，系统对比三种方案：

### 1. 核心实测收益对比（均为排除已物理共享后的“净新增可回收物理空间”）

| 真实实验场景（3~5 工作空间） | 去重前有效物理占用 | 方案 A：整文件去重 | 方案 B：64 KiB 固定块 | 方案 B：16 KiB 固定块 | 方案 B：4 KiB 固定块 | 方案 C：标准 FastCDC（ReFS 约束后） | 方案 C：4K 对齐切点 CDC | 理论无对齐限制 CDC（LayerFS 模型） |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Rust (官方 Cargo 1.97, 3 WS)** | 1,823.0 MiB | 97.2 MiB (5.3%) | **331.3 MiB (18.2%)** | 362.0 MiB (19.9%) | 396.2 MiB (21.7%) | 204.5 MiB (11.2%) | 346.9 MiB (19.0%) | 991.5 MiB (54.4%) |
| **Rust (官方 Cargo 1.97, 5 WS COW+1重建)** | 2,810.8 MiB | 95.2 MiB (3.4%) | **1,193.4 MiB (42.5%)** | 1,480.7 MiB (52.7%) | 未单独测 | 754.4 MiB (26.8%) | 1,365.7 MiB (48.6%) | 2,408.1 MiB (85.7%) |
| **Rust+NSH (`YuG-Git` 扩展, 3 WS)** | 3,540.7 MiB | 223.4 MiB (6.3%) | **626.2 MiB (17.7%)** | 667.6 MiB (18.9%) | 711.8 MiB (20.1%) | 362.8 MiB (10.2%) | 649.3 MiB (18.3%) | 1,993.1 MiB (56.3%) |
| **Rust+NSH (`YuG-Git` 18G Target×3)** | 24.67 GiB | **8.47 GiB (34.3%)** | 未全盘跑（53 GiB） | — | — | — | — | — |
| **Rust (`huacnlee/cargo`, 3 WS)** | 100.7 MiB | 2.0 MiB (2.0%) | 27.1 MiB (26.9%) | 28.7 MiB (28.5%) | 34.7 MiB (34.5%) | 26.8 MiB (26.7%) | 29.0 MiB (28.8%) | 38.7 MiB (38.4%) |
| **.NET (SDK 9 / net8, 3 WS)** | 5.17 MiB | **3.25 MiB (63.0%)** | 3.19 MiB (61.7%) | 3.25 MiB (63.0%) | 3.25 MiB (63.0%) | 3.09 MiB (59.9%) | 3.25 MiB (63.0%) | 3.31 MiB (64.1%) |
| **Node.js / npm (React+Vite, 3 WS)** | 55.25 MiB | **18.46 MiB (33.4%)** | 17.56 MiB (31.8%) | 18.17 MiB (32.9%) | 18.31 MiB (33.1%) | 17.87 MiB (32.3%) | 18.15 MiB (32.9%) | 19.70 MiB (35.7%) |
| **Node.js / pnpm (同卷 Store, 3 WS)** | 27.59 MiB | 0.41 MiB (1.5%) | 0.25 MiB (0.9%) | 0.38 MiB (1.4%) | 0.43 MiB (1.6%) | 0.13 MiB (0.5%) | 0.41 MiB (1.5%) | 0.72 MiB (2.6%) |

> 注：以上全部数据均源自 [benchmarks/results/dedup-research](../../benchmarks/results/dedup-research/) 原始 JSON 实测记录；`YuG-Git 18G Target×3` 中 8.47 GiB 收益来自独立 `.nsh` 工具链（~410 MB）与 15 个重写 `.rlib` 副本（~8.03 GiB）恢复共享。

### 2. 为什么方案 C（CDC）在 ReFS 上被明确否决？

实验数据给出了无可辩驳的定量证据：
1. **数学与物理根本冲突（相位失配问题）**：
   - CDC 的核心价值是抵御文件内任意字节插入/删除引起的移位（shift）。一旦发生长度非 4096 整数倍的插入，相同内容块在新旧文件中的偏移模 4096（相位 `offset % 4096`）几乎必然不同（同相位概率仅约 `1/4096`）。
   - 然而 ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 强制要求 `src_off % 4096 == 0` 且 `dst_off % 4096 == 0`；只有当 `src_off % 4096 == dst_off % 4096` 时，才能裁出内部对齐的完整簇进行克隆。
   - **实测失配率**：在官方 Cargo 3 WS 中 `phase_miss = 36,121 / 60,027`（**60.2% 命中块被迫丢弃**），导致 ReFS 实际可回收空间从理论 `991.5 MiB` 暴跌至 `204.5 MiB`（损失 79.4%），**反而远不如实现简单得多的 64 KiB 固定块（`331.3 MiB`）**！在 `YuG-Git` 扩展和 5 WS 实验上呈现完全一致的规律（失配率 40.6% ~ 51.5%，实际收益均低于 64 KiB 固定块）。
2. **4 KiB 对齐切点 CDC 变体（Aligned-4K CDC）同样缺乏优势**：
   - 将 CDC 切点强制限制在 4 KiB 边界后，虽不再产生相位失配，但它也失去了抵抗非 4 KiB 整数倍字节移位的能力（而代码/符号/路径变化几乎永远不是 4096 字节的整数倍）。
   - 实测结果显示：在全部 4 个技术栈及 5 WS 实验中，**Aligned-4K CDC 的回收空间始终低于 `16 KiB` 固定块**（如 5 WS 中 1,365.7 MiB vs 1,480.7 MiB；`YuG-Git` 中 649.3 MiB vs 667.6 MiB），却需要额外运行 Gear 滚动哈希（耗时更长、内存峰值高出 2.8 倍）。
3. **结论**：**正式否决方案 C（含标准 FastCDC 与 Aligned-4K CDC）**，不应用于基于原生 ReFS Block Cloning 的 YuGFS。

### 3. 方案 A（整文件）vs 方案 B（固定块）八维度综合对比

| 评估维度 | 方案 A：整文件去重 | 方案 B：固定块去重（以 64 KiB 为最优甜点；对比 16K/4K） | 方案 C：CDC（已否决） |
| --- | --- | --- | --- |
| **存储收益** | **场景两极分化**：在 npm (`node_modules`)、.NET (`bin/*.dll`)、完整重建/恢复的相同依赖文件上可回收 **95%~100%** 可去重空间；但在官方 Cargo/NSH 跨路径独立构建的 `.rlib/.pdb/.exe` 中因内嵌绝对路径，仅能回收 **3%~15%**。 | **显著高于方案 A**：在官方 Cargo/NSH 跨路径构建场景下，64 KiB 固定块可回收方案 A 的 **2.8~12.5 倍**（如 3 WS 端到端实测从 2.01 GiB 降至 1.28 GiB，净省 751 MiB / 36.5%；5 WS 额外多省 1.1 GiB）；在 npm/.NET 上与方案 A 持平。 | 受 ReFS 对齐限制，标准 CDC 反而**低于 64 KiB 固定块**；4K 对齐 CDC 也低于 16 KiB 固定块。 |
| **CPU 消耗** | **极低**：靠文件大小预筛 + LCN 对齐前缀跳过 + 首尾 8 KiB 快速指纹过滤掉 >90% 非重复文件；20 WS（18.1 GiB 逻辑）用户+内核 CPU 总计仅 4.88 s；增量热扫仅 0.67 s。 | **中等可控（64 KiB）**：需读所有 `>= 64 KiB` 文件并分块哈希（无法靠文件大小预筛）；3 WS（2.5 GiB）总耗时 **2.21 s**（CPU 1.47 s）。4 KiB 块耗时和 CPU 增长 3~4 倍。 | **高**：全文件逐字节 Gear 滚动哈希 + 块哈希，5 WS 耗时 5.74 s（CPU 3.86 s）。 |
| **内存消耗** | **极低**：20 WS（2.8 万文件）峰值 WorkingSet 仅 **23.6 MiB**；53 GiB `YuG-Git` 峰值仅 **32.4 MiB**。 | **64 KiB 极省，4 KiB 膨胀**：每 1 GiB 唯一数据，64 KiB 块索引仅需 **~1 MiB**（16K 需 ~4 MiB，4K 需 ~16 MiB）。3 WS 实测 64 KiB 峰值内存仅 **11.7 MiB**。 | 5 WS 峰值内存 **61.2 MiB**（约为 64 KiB 固定块的 3 倍）。 |
| **磁盘 I/O** | **最低**：仅读大小碰撞且未物理共享的文件；结合持久化增量索引，零变更热扫读 I/O 为 **0 B**，1% 变更读 I/O 下降 **92.5%**。 | **较高（冷扫）**：须顺序读取全部符合阈值的大文件；若仅对大构建产物（如 `>= 256 KiB` 的 `.rlib/.pdb/.exe/.dll`）或未命中整文件去重的文件执行，并叠加文件级增量索引，可大幅压低 I/O。 | 与方案 B 相当或更高（需全量读取所有 `>= cutoff` 文件）。 |
| **Extent 碎片化与读写衰减** | **几乎零碎片**：32 MiB 整文件克隆后仅 4 extents，顺序读 **1,887 MB/s**；20 WS 去重前后平均 extents/file 仅从 `2.03 -> 2.04`。 | **强依赖块大小**：<br>• **64 KiB 实测可控**：3 WS 真实执行后，平均 extents/file `1.79 -> 2.67`（P95 `3 -> 5`, max 589），顺序读 1,196 MB/s，去重后 `cargo build` 空跑 `59.8 ms` 无衰减。<br>• **16 KiB 明显碎片化**：平均 extents `1.76 -> 3.92`，max 飙至 1,274。<br>• **4 KiB 灾难性衰减**：32 MiB 交错文件 8,192 extents，顺序读暴跌 **91.7%**（157.5 MB/s，12 倍退化）。 | 高碎片化，且小块不规则切分难以合并连续段。 |
| **实现复杂度** | **低**：文件级预筛、单句柄全文件校验、单次/分段克隆，状态机极简。 | **中等**：需块哈希表、连续区间合并（实测合并后 3 WS 仅需 1,651 次 ioctl）、局部区间逐字节核验、块级索引失效与清理。 | **高**：滚动哈希、跨窗口边界状态、相位对齐裁剪、复杂索引维护。 |
| **数据安全性** | **最高**：单文件持 `FILE_SHARE_READ` 句柄一次性全量校验 + 克隆，中途崩溃逻辑内容 100% 无损。 | **高（需严格实现）**：必须在目标文件持 `FILE_SHARE_READ`、源文件持 `FILE_SHARE_READ` 期间对每个待克隆区间逐字节核验一致后再调用 `FSCTL_DUPLICATE_EXTENTS_TO_FILE`；跨多源文件时按字典序或单源顺序打开防死锁。 | 同方案 B，边界偏移计算出错风险更高。 |
| **长期维护成本** | **极低**，与 YuGFS 现有 `storage` 和 `stats/deep` 模块无缝契合。 | **中低**（若限定为 64 KiB 固定块、无复杂持久化块索引或仅文件级脏检测）。 | **高**（收益负性价比，维护不划算）。 |

---

## 五、增量扫描、去重时机与并发安全研究

### 1. 增量扫描机制评估（实测 + 架构分析）

| 机制 | 本机实测 / 核验结论 | 适用性与风险 |
| --- | --- | --- |
| **文件大小预筛 + 过滤 `< 4 KiB`** | 实测直接剔除全部唯一大小文件及物理上不可去重的 `< 4 KiB` 小文件；在 20 WS 中单靠预筛即跳过 33% 文件，耗时 `< 1 ms`。 | **必选第一道防线**，零状态维护成本。 |
| **LCN 对齐前缀预跳过（`FSCTL_GET_RETRIEVAL_POINTERS`）** | 在 `YuG-Git` 53.4 GiB 实验中暴露关键优化点：非对齐尾簇无法共享，因此**必须只比较前 `floor(size / 4096)` 个完整簇的 LCN 序列**。凡已与主本共享全部完整簇的文件无需读盘算哈希，可削减 **80%+** 对已 COW 共享文件的无效读 I/O。 | **强烈推荐**，且直接复用 `crates/core/src/stats/deep.rs` 现有能力。 |
| **持久化内容哈希索引（SQLite: `VolumeSerial + FileId + Size + LastWriteTime + ChangeTime -> SHA256`）** | 在 20 工作空间（29,016 文件 / 22.9 GiB）上实测（`08_scale_and_incremental.json`）：<br>• 冷启动全扫：**37.64 s**（读 22.93 GiB，SQLite DB 仅 **6.19 MiB**）<br>• 零变更热扫：**0.67 s**（读 **0 B**，加速 **55.8 倍**）<br>• 1% 文件修改增量扫：**1.79 s**（读 1.71 GiB，加速 **21.0 倍**，读 I/O 降 **92.5%**）。 | **最佳增量方案**！天然抵抗文件重命名（以 `FileId` 为主键而非路径）；元数据失效由 `(Size, LastWriteTime, ChangeTime)` 三元组判定；且**索引仅作候选提示，绝不替代克隆前的逐字节实时核验**，故即使索引陈旧、损坏或手工篡改也**零数据安全风险**（最多多算一次哈希或清理重建索引库即可恢复）。 |
| **USN Journal（`FSCTL_READ_USN_JOURNAL`）** | 本机受管 ReFS 卷实测 `fsutil usn queryjournal` 返回：**`错误: 卷更改日志处于非活动状态`**！ | **不推荐作为必需依赖**。原因：1) 受管 ReFS 卷默认未开启 USN Journal；2) 启用与读取卷级 USN Journal 需管理员权限，与普通用户无特权运行冲突；3) Journal 满后截断（`ERROR_JOURNAL_ENTRY_DELETED`）仍需回退全盘扫描。因此应以“轻量目录遍历 + FileId 元数据缓存索引”为默认方案（实测 2.9 万文件热扫仅 0.67 s，完全无需常驻服务或管理员权限）。 |

### 2. 去重执行时机评估

结合并发活写竞争实测（`02_concurrency.json` 中 `active_writer_interaction`）：当构建工具持续向文件写入时，若去重器并发尝试以 `FILE_SHARE_READ` 打开文件，虽然不会损坏数据，但在 800 ms 内**导致写者遭遇 95 次 `ERROR_SHARING_VIOLATION`**，会直接打断 `cargo` / `rustc` / `msbuild` / `vite` 正常构建！

因此去重时机必须遵循**“绝不抢占活跃构建”**原则：
1. **用户主动触发（MVP 首选）**：如 `yugfs dedup [--dry-run] [--mode whole|hybrid-64k] [--min-reclaim 128MB]`，可控、透明、零后台常驻开销。
2. **Agent 任务完成后 / 工作空间归档前触发（推荐自动化时机）**：在工作空间确认无活跃构建进程（可结合 YuGFS 现有 `lease` 状态 + 最近写入冷却时间，如 `mtime` 距今超过 60 秒）时执行一次增量去重。
3. **空间阈值门控**：结合 `yugfs doctor` 现有卷容量监控，当卷已用比例或 VHDX 膨胀率超过阈值、且预估可回收空间超过门限（如 `>= 256 MiB`）时提示或按策略触发。
4. **不引入常驻后台守护进程**：严格遵守设计约束，避免持续后台 I/O 和内存驻留。

### 3. 并发安全与故障恢复机制（实测验证）

1. **为什么仅靠 `mtime` 或先校验后重开绝不安全**：反面实验 `unsafe_share_mode_silent_overwrite_reproduced` 已 100% 复现——若允许并发写（`FILE_SHARE_WRITE`）或在校验与克隆之间释放句柄，外部新写入的数据会被 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 静默覆盖回旧数据，造成严重数据丢失。
2. **零 TOCTOU 的原生句柄协议（已实测验证）**：
   - 打开源文件：`GENERIC_READ`，共享模式 **`FILE_SHARE_READ (0x1)`**（允许外部正常读，内核级禁止外部写、截断、删除、重命名）。
   - 打开目标文件：`GENERIC_READ | GENERIC_WRITE`，共享模式 **`FILE_SHARE_READ (0x1)`**（同样允许外部并发读，内核级拒绝任何外部写/删/重命名/原子替换，全部返回 `os error 32`）。
   - 若任一句柄因正被占用打开失败（`SHARING_VIOLATION`），**立即安静跳过该文件**，绝不重试争抢。
   - 在**同一对持锁句柄生命周期内**顺序完成：① 核验非重解析点与长度不变 → ② 逐字节比对（或按待克隆区间逐块比对）确认源与目标内容 100% 比特一致 → ③ 冻结时间戳（`FILE_BASIC_INFO = -1`，防御性双保险） → ④ 执行 `FSCTL_DUPLICATE_EXTENTS_TO_FILE`（大文件按 `<= 1 GiB` 分段）→ ⑤ 关闭句柄。
3. **进程崩溃与断电恢复（已实测验证）**：
   - 实验 `process_crash_mid_clone_integrity` 证实：由于克隆前已确认源与目标对应区间**内容完全一致**，即便分段克隆进行到 4/16（16 MiB/64 MiB）时被 `TerminateProcess` 强杀，目标文件前半段指向源物理簇、后半段保持原物理簇，**两段合起来的逻辑字节流始终 100% 等同于原文件，不存在半写撕裂或损坏**，重启后幂等续跑即可。
   - **磁盘空间不足风险边界**：本实验未将 130 GiB 实测卷填满以触发真实 `ERROR_DISK_FULL`（未验证假设，见下节说明）；根据 ReFS 元数据更新原理，块克隆更新引用计数表需要少量空闲元数据空间，当卷剩余空间极度紧张时 `DeviceIoControl` 会失败并返回错误，而不会破坏原文件数据；工程上应在执行前复用 `yugfs doctor` 的容量保护门限（如剩余空间 `< 512 MiB` 时拒绝或谨慎分段执行）。

---

## 六、八个核心问题明确回答

> 以下每条回答严格区分 **【已实测】**、**【理论推算】** 与 **【未验证假设】**。

### 1. ReFS 主动内容去重是否可行？
**可行（已实测证实）。**
- **【已实测】**：在 Windows 11 22631 ReFS 3.10（4 KiB 簇）上，可以直接对两个已存在且物理独立的相同文件原地调用 `FSCTL_DUPLICATE_EXTENTS_TO_FILE`（及 `_EX`）建立块共享关系；重复物理块在 ReFS 后台 Checkpoint（实测约 8~12 秒）后真实释放回卷可用空间；去重后完整保留 COW 独立语义、FileId、时间戳、ACL 和属性，且在 8 线程并发、进程中途强杀场景下数据 100% 完好。
- **【已实测硬约束】**：`< 4 KiB` 小文件及非 4 KiB 对齐文件的尾簇无法物理共享；单物理簇最大引用上限为 8176（克隆 8175 次后返回 `os error 347`）；源为稀疏文件不能克隆到非稀疏目标；Integrity Streams 设置必须一致。

### 2. 能否在不改变正常文件读写路径的情况下实现？
**完全可以（已实测证实）。**
- **【已实测】**：去重完全发生在正常读写路径之外的离线/空闲扫描阶段，仅通过标准 Win32 `DeviceIoControl(FSCTL_DUPLICATE_EXTENTS_TO_FILE)` 更新 ReFS 内部 VCN→LCN 映射表。不需要 FUSE、不需要文件系统驱动、不需要常驻代理进程、不引入重解析点或硬链接。去重后 `cargo build --offline`、`dotnet build --no-restore`、`vite build` 及生成的可执行文件均沿原路径零修改正常运行且不触发不必要重编译。

### 3. 整文件去重、固定块去重、CDC 哪种方案更适合 YuGFS？
**结论：推荐“方案 A（整文件去重）为主 + 可选大文件方案 B（64 KiB 固定块去重）分层架构”；明确否决方案 C（CDC）以及 `4 KiB` 细粒度固定块。**
- **【已实测】**：
  - **方案 C（CDC）被否决**：受 ReFS 4 KiB 簇边界约束，标准 FastCDC 50%~60% 的命中块因相位失配无法块克隆，实际收益反而不如 64 KiB 固定块；4 KiB 对齐切点 CDC 收益亦不如 16 KiB 固定块，复杂度与 CPU/内存成本最高。
  - **方案 A（整文件）是基础必选**：在 `.NET`（省 63%）、`npm`（省 33.4%，独立副本近 100% 回收）、`YuG-Git` 完整恢复相同 `.rlib/.nsh`（省 8.47 GiB / 34.3%）场景下，耗时极短、零碎片、安全性最高。
  - **方案 B（64 KiB 固定块）是官方 Rust/Cargo & NSH 跨路径构建场景的关键增效层**：在官方 Cargo 3~5 工作空间实测中，方案 A 因路径嵌入只能省 3.4%~5.3%，而 **64 KiB 固定块实测省 18.2%~42.5%（方案 A 的 3.4~12.5 倍）**，耗时仅 2.2~2.9 秒，索引每 GiB 仅占 ~1 MiB，平均 extent 从 1.79 增至 2.67（可控），且去重后 `cargo build` 无退化；而 `4 KiB` 固定块因实测会导致顺序读暴跌 91.7%（12 倍衰减）而被否决。

### 4. 在真实多 Agent 工作空间中，可以额外节省多少磁盘空间？
**高度取决于技术栈与既有共享策略（以下均为排除既有 COW/硬链接后的净额外节省，【已实测】）：**
- **场景 1（高收益：30% ~ 65%）**：
  - 未继承 COW 或缓存失效重建后的普通工作空间：官方 Cargo 20 个普通 Worktree（18.92 GiB 物理）单靠方案 A 可额外省 **9.61 GiB（50.8%）**；`YuG-Git` 3 个 18.5 GiB NSH target 出现 `.nsh` 重复和 15 个重写 `.rlib` 时，方案 A 净省 **8.47 GiB（34.3%）**；`.NET` 3 工作空间方案 A 净省 **63.0%**；`npm` 3 工作空间中对独立安装副本净省 **33.4%**（相对独立副本自身省近 95%）。
  - 官方 Cargo/NSH 已用 YuGFS COW 但存在增量重建/跨路径编译（5 工作空间，纯 COW 占 2.74 GiB）：叠加 **64 KiB 固定块**可额外再省 **1.17 GiB（42.5%）**；3 工作空间端到端实测净省 **751 MiB（36.5%）**。
- **场景 2（低收益：< 6%）**：
  - 已由 YuGFS COW 良好维护且未重建缓存的纯增量工作空间（如 `n=3` 纯 COW 且零重建，仅省 `72 KiB`）；
  - 已使用 **`pnpm` 同卷 Store 硬链接**（3 WS 仅额外省 `0.41 MiB / 1.5%`）；
  - 已使用 **`huacnlee/cargo` 全局共享 `$CARGO_HOME/targets`**（3 WS 方案 A 仅省 `2.0 MiB / 2.0%`，64 KiB 固定块可省 `27.1 MiB / 26.9%`）。
- **【理论推算】**：在 10~20 个长期运行的官方 Cargo / NSH / .NET / npm 混合 Agent 工作空间中（伴随周期性 `clean`、分支依赖切换和部分非 COW 创建），“YuGFS COW + 整文件/64 KiB 分层主动去重”预期可将长期总物理占用在纯 COW 基础上**再降低 20% ~ 45%**，相比普通 Worktree 累计节省 **65% ~ 85%**。

### 5. 去重消耗的 CPU、内存、磁盘 I/O 是否值得？
**按需增量触发下非常值得；无门控高频全量扫描则不值得。**
- **【已实测】**：
  - 方案 A（整文件）：20 工作空间（18.1 GiB 逻辑 / 28,180 文件）冷扫耗时 37.6 s（CPU 4.88 s，峰值内存 23.6 MiB），结合 SQLite 持久化索引后，**零变更热扫仅 0.67 s（0 B 读 I/O），1% 变更增量扫仅 1.79 s（读 1.71 GiB）**。若叠加“LCN 对齐前缀跳过”，连冷扫对已共享 COW 文件的读 I/O 也能再削减 80%+。
  - 方案 B（64 KiB 固定块）：3 工作空间（2.5 GiB）端到端扫描+哈希+克隆仅 **2.21 s**（CPU 1.47 s，峰值内存 11.7 MiB），换回 **751 MiB** 真实物理空间（约 **340 MiB/s 净空间回收效率**）。
- **代价边界**：如果在 50+ GiB 体量上无索引、无 LCN 跳过地频繁全扫，会带来数十 GB 磁盘读 I/O（实测 `YuG-Git` 53 GiB 未优化冷扫读 45.3 GiB、耗 84.5 s），因此必须以**增量索引 + LCN 跳过 + 空间阈值/空闲触发**为前提。

### 6. 对文件系统长期性能及稳定性有什么影响？
- **【已实测】**：
  - **方案 A（整文件去重）**：对 extent 碎片化几乎无影响（20 WS 平均 extents/file `2.03 -> 2.04`；32 MiB 单文件顺序读 1,887 MB/s），长期生命周期实验（二次去重 + 删除 10/20 工作空间 + 剩余空间编译）全程稳定无性能衰减。
  - **方案 B（64 KiB 固定块）**：产生温和碎片增长（3 WS 平均 extents `1.79 -> 2.67`，P95 `3 -> 5`；32 MiB 极端跨源交错 512 extents 顺序读下降 ~37%，随机 4K 读无衰减，去重后 Cargo 构建零衰减）。
  - **方案 B（4 KiB 固定块）**：极端跨源交错下产生 8,192 extents，顺序读暴跌 **91.7%**，明确存在严重性能退化风险。
  - **异步空间回收与 VHDX 膨胀**：ReFS 释放重复簇后在 8~12 s 内归还卷可用空间；但对于**稀疏 VHDX 宿主镜像**，ReFS 内部释放空间不会自动缩小 `.vhdx` 宿主文件体积，仍需配合 YuGFS 现有在线 TRIM / VHDX 压缩机制（`yugfs volume compact-preflight`）。
- **【未验证假设】**：持续数月、数百轮“创建→64 KiB 块去重→局部 COW 改写→删除”后，ReFS 卷级元数据表膨胀、Allocator 碎片及极低空闲空间（`< 1%`）下的极端稳定性尚未进行跨月长跑压测，后续若正式落地需补充多轮长期压测与单文件 extent 上限熔断（例如单文件已有 extents > 64 时跳过块级去重）。

### 7. 是否值得作为 YuGFS 的正式功能？
**值得，但应定位为“按需/空闲触发的辅助存储优化命令（互补 YuGFS COW）”，而非替代 COW 或常驻后台服务。**
- 理由：
  1. 在官方 Cargo/NSH、.NET、npm 以及长期演化后 COW 退化的多 Agent 工作空间中，实测可带来 **30% ~ 63%** 的显著额外物理空间回收；
  2. 整文件 + 可选 64 KiB 固定块方案实现可控、零驱动、零读写路径侵入、数据安全可通过原生 `FILE_SHARE_READ` 句柄严格闭环；
  3. 仅当用户显式调用或在 Agent 任务间隙按阈值触发时运行，不会对日常构建或已高效共享的场景（`pnpm`、`huacnlee/cargo`）引入任何持续负担。

### 8. 如果值得，推荐的架构、执行策略及最小实现范围（MVP）是什么？

#### 推荐架构（零驱动、零常驻、分层可演进）
```text
yugfs dedup [roots / --repo / --all] [--mode whole | hybrid-64k] [--dry-run] [--json]
   │
   ├─ 1. 准入与安全门控：
   │     • 校验 ReFS + blockRefcounting + clusterBytes；检查卷空闲空间安全底线（>= 512 MiB）
   │     • 避开活跃构建：检查 workspace lease / 文件静默冷却期（默认 mtime 距今 >= 60s）
   │
   ├─ 2. 轻量发现与增量预筛：
   │     • 跳过重解析点、硬链接去重、过滤 < clusterBytes (4 KiB) 文件
   │     • 复用 stats/deep.rs 查询物理簇；提取“前 floor(size/cluster) 完整簇 LCN 前缀”
   │     • 结合本地 SQLite 增量索引 (VolumeSerial, FileId, Size, LWT, CT -> SHA256)
   │       -> 零变更文件 0 读盘；已完整 LCN 共享文件直接跳过
   │
   ├─ 3. 分层去重引擎：
   │     • 第一层（默认开启，方案 A 整文件）：大小预筛 -> 首尾 8 KiB 指纹 -> SHA-256 -> 选非稀疏主本
   │     • 第二层（可选开启，方案 B 64 KiB 固定块）：仅针对大文件（如 >= 256 KiB 且常见构建产物，
   │       且当前 extent_count <= 64 以防碎片失控）执行 64 KiB 对齐分块 + 连续区间合并
   │
   └─ 4. 事务级安全执行与可观测性：
         • 源/目标同时以 FILE_SHARE_READ (0x1) 打开（遇忙立即跳过，绝不打断构建）
         • 持锁期间逐字节/逐区间核验一致 -> 冻结时间戳 -> FSCTL_DUPLICATE_EXTENTS_TO_FILE (<= 1 GiB/段)
         • 遇 os error 347 (8176 引用上限) 自动切换新主本
         • 接入现有 stats 模块：严格区分 logicalDuplicateBytes / alreadySharedBytes / reclaimedPhysicalBytes
```

#### 最小实现范围（MVP，分两期推进）
- **Phase 1（MVP — 最小安全可用版）**：
  - 新增 `yugfs dedup` 子命令（默认 `--dry-run` 预览或显式执行，支持 `--json`），**仅实现方案 A（整文件去重）**。
  - 内置：`< 4 KiB` 过滤、LCN 对齐前缀跳过、SQLite `FileId` 增量缓存、`FILE_SHARE_READ` 零 TOCTOU 逐字节复核、静默冷却期保护、接入 `yugfs stats` 统一物理簇口径（严禁将已共享数据重复计入节省空间）。
  - 预期覆盖 `.NET`、`npm`、独立重建 Worktree、失效恢复的 `.nsh`/`.rlib` 等高确定性场景，代码增量小、风险接近于零。
- **Phase 2（增强版 — 按需启用）**：
  - 增加 `--mode hybrid-64k`（仅对 `>= 256 KiB` 且未命中整文件去重的文件执行 `64 KiB` 固定块去重，并配置单文件 extent 上限熔断，如 `max_extents = 64`），专门释放官方 Rust/Cargo 及 NSH 跨路径编译产物中的 30%~45% 额外物理空间。
  - 在正式默认开启前，补齐跨百轮生命周期长跑压测与极低剩余空间恢复测试。
