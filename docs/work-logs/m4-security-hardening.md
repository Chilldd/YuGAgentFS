# M4 安全加固与工程质量验证日志 · 2026-12-25

> 审查基线：`124525a`（文档体系重组）与 `52cbde0`（新增 `volume automount`、`SKILL.md` 及 `baseline apply` 后）<br>
> 对应主要提交：`827a301`、`ce241d4`、`d6e2241`、`310ab24`、`122615a`、`1168519`、`8e5833c`、`490d324`<br>
> 验证环境：Windows 11（Build 22631）、Rust/Cargo 稳定版、本机受管 ReFS 工作卷（`D:\YuG-Workspaces\yugfs.volume`，4 KiB 簇）。

---

## 1. 基线源码审查核实清单（基于 `124525a` / `52cbde0`）

本轮首先对照 `124525a` 及最新基线 `52cbde0` 的源码与测试进行了全量只读核查，明确区分**已确认存在的缺陷/缺口**与**既有已完备实现的能力**。

### 1.1 已确认缺陷与关键缺口（本阶段逐项修复）

| 优先级 | 模块 | 审查发现的真实缺陷/缺口 | 实际风险与影响 |
|---|---|---|---|
| **P0** | Workspace 删除与占用保护 | `workspace remove` 仅检查常规脏工作树与 Git 锁，未拦截处于 detached HEAD 且未被任何分支/标签/远程引用保存的提交；未区分已登记受管缓存与未知忽略文件（如 `.env`、私密配置或用户数据）；缺少协作式外部租约机制 | 直接删除可能造成用户未建分支的提交永久丢失、误删 `.env` 等未跟踪且被忽略的私有文件，或在外部会话仍占用工作空间时发生并发误删 |
| **P0** | Volume 建卷可靠性与容量控制 | `volume create` 缺乏持久化阶段操作日志（Operation Journal）与宿主目录互斥锁，中断后无结构化诊断与幂等恢复命令；ReFS 卷内与宿主 NTFS 双侧容量仅在 `doctor` 中事后告警，未在建卷、工作空间与基线写入前硬阻断，也缺少定量 VHDX 膨胀指标 | 建卷中途失败或进程强杀易遗留未登记 VHDX/已挂载卷且难以安全判定归属；ReFS 卷内看似充足但宿主 NTFS 空间不足时，动态 VHDX 扩容会直接失败甚至导致卷脱机 |
| **P1** | Git 全局清理范围 | 缺少显式受控的仓库级 Git Worktree 清理入口，若在移除/恢复路径中隐式执行 `git worktree prune`，会波及同仓库其他工具或离线/未挂载卷上的 Worktree | 误注销外部工具（如 IDE / 独立 Worktree 管理器）或当前未挂载受管卷上的有效 Worktree 登记 |
| **P1** | Baseline 完整性与 BuildFacts 模型 | Baseline 仅在读取前核验目录身份与元数据签名，缺少基于文件内容的流式 SHA-256 摘要校验与发布后文件只读属性保护；`BuildFacts` 未区分真实观测、受控声明与工具推断建议，也缺少缓存语义分类与分技术栈跨提交复用层级模型 | 无法检测同大小同时间戳的内容篡改或事后篡改，普通外部误写无 OS 只读属性拦截；建议配置可能与真实构建事实混淆 |
| **P1** | 核心模块可维护性 | `crates/core/src/workspace/lifecycle.rs`（5,854 行）与 `crates/core/src/workspace/baseline.rs`（4,646 行）单文件体量过大，记录、锁、校验、删除、恢复、测试高度耦合 | 代码导航、变更评审与局部回归成本高 |
| **P1** | 契约正式化、故障测试与 CI | CLI 契约仅有已归档的 M0 草案，缺少覆盖现行全部子命令的正式 JSON Schema；缺少统一可复用的测试故障注入机制；仓库尚未建立自动化 Windows CI 工作流 | 上层消费方缺少机器可校验的正式契约依据；异常/中断/持久化失败路径回归依赖零散桩代码；提交缺少自动门禁 |
| **P2** | Standard 模式与 ReFS 耦合 | 当前 `init` 与 `workspace create --mode standard` 仍绑定 ReFS 管理根校验，普通 NTFS 卷无法直接使用纯 Git Worktree 管理能力 | 限制了在无 ReFS/Dev Drive 机器上仅使用标准化工作空间管理能力的演进路径 |

### 1.2 已核实的既有实现能力（保留并延续）

核查确认基线 `124525a` → `52cbde0` 已稳定具备以下核心能力，本阶段在不破坏其既有行为的前提下进行加固与扩展：
- **底层存储与安全**：逐级句柄锚定防换链（`Chain`）、ReFS 精确簇对齐块克隆、普通稀疏文件保留与 `sparseHoleBytes` 统计、Cargo/NSH 树内闭环多硬链接 CoW 拆分、pnpm 内部/跨子包 Junction 重建与元数据路径修正。
- **受管卷基础与自动挂载**：`volume mount` 的 `VirtualDiskId` / 卷 GUID / 磁盘区段多因子核验；`5a547ea` 已实现基于 Windows Task Scheduler 2.0 COM 的 `volume automount enable|disable|status`。
- **外部 Worktree 缓存注入**：`52cbde0` 已实现 `baseline apply`（单跳受限 Junction 解析、`--match exact|compatible`、`--if-missing skip`、ReFS 卷内并发锁与幂等 `alreadyApplied`）。
- **权限与诊断基础**：跨权限协调锁、普通用户日常运行与基础 `doctor` 环境汇总。

---

## 2. 关键修改与技术决策

### 2.1 P0 · 工作空间安全删除保护与协作式 Lease（`827a301`）
- **删除前多维安全保护**：
  - 核查 detached HEAD 提交是否被任一本地分支、标签或远程引用保存，未保存或无法确认时非 `--force` 返回 `UNSAVED_COMMITS` 并给出精确建分支指引；
  - 对 `git status --ignored` 输出按已跟踪修改、未跟踪文件、已登记受管缓存、未知忽略文件精细分类，非 `--force` 拦截 `DIRTY_WORKSPACE` 与 `UNKNOWN_IGNORED_FILES`（如 `.env`、私钥或手工数据），并扫描受管缓存目录内敏感路径与核验受管缓存对象 ID；
  - 统一探测活跃外部租约（`WORKSPACE_IN_USE`）、活跃构建锁（`.cargo-lock` 等）与当前工作目录占用（`FILE_IN_USE`）。
- **协作式外部租约（`workspace lease`）**：
  - 新增 `workspace lease acquire|release|list` 子命令及 `crates/core/src/workspace/lifecycle/lease.rs`；
  - 租约元数据持久化在 `<YUGFS_HOME>/leases/<hash(workspaceId)>/`，CLI 租约通过目标进程 PID 存活性（`OpenProcess` / `GetExitCodeProcess`）判断活跃状态，Rust 库内 `WorkspaceLease` RAII 句柄同时持有 OS 文件锁（`lockBacked: true`）；
  - 在 `workspace info` 中显式暴露 `usageState`、`activeLeases`、`activeBuildDetected`、`headPreservation`、`unknownIgnoredCount`/`unknownIgnoredSample` 与保护边界说明。

### 2.2 P0 · Volume Operation Journal、异常恢复与双侧容量预检（`ce241d4`、`310ab24`）
- **建卷操作日志与宿主互斥锁**（`crates/core/src/volume/journal.rs`）：
  - 在 `<YUGFS_HOME>/locks/` 基于 `LockFileEx` 实现宿主目录建卷互斥锁（路径大小写规范化哈希，防同目录并发建卷或恢复竞争）；
  - 在 `<YUGFS_HOME>/journals/<operationId>.json` 采用“写临时文件 → `sync_all` → 原子重命名”持久化 11 态 `VolumeStage`（`creating` → `created` → `attached` → `initialized` → `partitioned` → `formatted` → `mounted` → `validating` → `ready` / `failed` / `recovery-required`）及全链路对象身份。
- **抽象 `VolumeOps` 与非破坏性 `volume recover`**（`crates/core/src/volume/ops.rs`、`recovery.rs`）：
  - 抽取底层虚拟磁盘、分区与挂载点操作接口 `VolumeOps`，支持真实 Win32 实现与高保真内存状态机测试；
  - 新增 `yugfs volume recover [--dry-run] [--home 路径] [ID]`，恢复时绝不盲信日志阶段，始终实时交叉核验宿主目录、镜像、入口、`VirtualDiskId`、`BusType == 15`、GPT、卷 GUID、磁盘区段与 ReFS 块克隆能力；
  - 严格坚守非破坏原则：仅在“创建 VHDX 前中断清理过期日志”或“已挂载未登记卷全部身份实时核验一致时补写正式登记记录并清理日志”两类场景自动恢复，其余 7 类异常一律输出 `manual_required` 与人工处置建议，绝不自动删 VHDX、重格、重分区或强卸。
- **双侧容量评估与写入预检**（`crates/core/src/volume/capacity.rs`、`310ab24`）：
  - 明确量化阈值：ReFS 卷内硬阻断 `512 MiB` / 低空间告警 `5 GiB`；宿主 NTFS 硬阻断 `1 GiB` / 低空间告警 `10 GiB`；VHDX 显著膨胀告警（宿主分配 `≥ 4 GiB`、大于卷内占用 `2x` 且估算可回收 `≥ 2 GiB`）；
  - 将 `enforce_volume_capacity` 接入 `volume create`、`workspace create`、`baseline create` 与 `baseline apply`（触发硬阻断返回 `DISK_FULL` 并附带 `CapacityReport`），并将 `currentCapacity`、`managedVolumes[].capacity` 及未清理日志提醒接入 `yugfs doctor`。

### 2.3 P1 · 受限 Git 全局清理（`827a301`）
- 新增 `yugfs workspace prune-git [--repo 路径] (--dry-run | --yes)` 及 `crates/core/src/workspace/lifecycle/prune_git.rs`；
- 移除/恢复流程绝不静默执行仓库级 `git worktree prune`；`prune-git` 强制要求传入 `--dry-run` 或 `--yes`，并对每条待修剪 Worktree 标注 `managedByYugfs`，存在外部或离线路径候选时明确告警。

### 2.4 P1 · BuildFacts 事实模型与 Baseline 内容完整性/只读保护（`d6e2241`）
- **Baseline 内容完整性与只读保护**：
  - 底层 `storage::platform` 新增基于安全句柄的流式 SHA-256 树内容摘要（`hash_tree_contents_verified`，支持受控 pnpm 内部 Junction 校验）与安全递归只读属性设置（`set_tree_readonly_verified`）；
  - Baseline 发布时记录每个条目的 `contentDigest` 与 `fileCount`，对文件施加 `FILE_ATTRIBUTE_READONLY`（删除/裁剪/恢复自身时再受控解除），并输出 `readonlyProtected`、`immutabilityMode` 与 `sourceStabilityNote`；
  - 新增 `yugfs baseline info <目标> --verify`，同时在派生（`workspace create --baseline`）与注入（`baseline apply`）读取前强制复核，检测到篡改返回 `BASELINE_TAMPERED` 并附 `BaselineIntegrityReport`；对旧版无摘要基线保持向后兼容并发出显式警告。
- **BuildFacts 事实模型强化**（`crates/core/src/workspace/profiles/build_facts.rs`）：
  - 引入 `FactProvenance`（`observed` / `declared` / `suggested` / `unknown`），明确区分观测事实、受控声明与工具建议值，防止建议值冒充已验证事实通过严格校验；
  - 引入 `CacheRootSemantics`（`build-artifacts` / `dependency-store` / `framework-cache` / `mixed` / `unknown`）、分技术栈独立跨提交策略（`StackCompatibilityPolicy` 与 `ReuseTier`）及敏感凭据值拦截过滤，所有新字段均带 `#[serde(default)]` 兼容既有 JSON 记录。

### 2.5 P1 · 核心模块单一职责拆分（`122615a`、`1168519`）
在保持公开 API 与全部行为零变更的前提下，拆分两大核心文件：
- **`workspace/lifecycle.rs`（原 5,854 行）→ `workspace/lifecycle/`（9 个子模块）**：
  - `mod.rs`（83 行）、`record.rs`（290 行）、`lock.rs`（259 行）、`lease.rs`（485 行）、`inspect.rs`（682 行）、`remove.rs`（903 行）、`recovery.rs`（894 行）、`prune_git.rs`（123 行）、`tests.rs`（1,630 行）。
- **`workspace/baseline.rs`（原 4,646 行）→ `workspace/baseline/`（10 个子模块）**：
  - `mod.rs`（334 行）、`record.rs`（306 行）、`lock.rs`（62 行）、`integrity.rs`（386 行）、`create.rs`（482 行）、`inspect.rs`（307 行）、`resolve.rs`（206 行）、`remove.rs`（473 行）、`recovery.rs`（640 行）、`tests.rs`（1,333 行）。

### 2.6 P1 · 统一故障注入、正式 JSON Schema 与 Windows CI（`8e5833c`、`490d324`）
- **统一故障注入框架**（`crates/core/src/fault.rs`、`crates/core/tests/fault_injection.rs`）：
  - 定义 9 类 `FaultKind`（`IoError`、`AccessDenied`、`DiskFull`、`NotFound`、`IdentityChanged`、`LockContention`、`SimulatedCrash`、`PersistenceFailure`、`GitFailure`）与线程局部 RAII `FaultGuard`，支持 panic 安全清理与多线程隔离；
  - 仅在 `#[cfg(any(test, feature = "fault-injection"))]` 下编译，默认特性测试专门验证常规/Release 构建不读取环境变量、不暴露故障注入通道。
- **正式 CLI JSON Schema 契约**（`schemas/yugfs-cli-v1.schema.json`、`schemas/README.md`、`crates/cli/tests/contract.rs`）：
  - 产出 Draft 2020-12 正式 Schema（1,784 行），覆盖全部 23 个子命令、成功/失败/部分成功/Dry-Run/取消（`status: "cancelled"`, 退出码 `130`）与全部结构化类型；
  - 在 `crates/cli/tests/contract.rs` 中实现纯 Rust Draft 2020-12 校验器，直接加载正式 Schema 文件回归验证真实 CLI 输出与核心序列化载荷。
- **Windows CI 流水线**（`.github/workflows/ci.yml`）：
  - 在 `windows-latest` 上自动执行格式校验、类型检查、默认与 `fault-injection` 双特性 Clippy（`-D warnings`）、Tier 1 自动化测试（默认 + 故障注入）、Tier 2 ReFS `#[ignore]` 测试审计清单输出与 Release 构建。

### 2.7 P2 · Standard 模式与 ReFS 解耦设计
- 本阶段完成工作空间生命周期安全边界与存储能力解耦两篇设计沉淀（参见 [workspace-lifecycle.md](../design/workspace-lifecycle.md) 与 [storage-capability-decoupling.md](../design/storage-capability-decoupling.md)）；
- 为控制本阶段改动风险，将“允许 `standard` 模式在 NTFS 等常规卷脱离 ReFS 强依赖运行”的运行时代码实现纳入后续独立里程碑（M5），本阶段保持现有 ReFS 边界不变。

---

## 3. 自动化测试分层与本机实测结果

### 3.1 静态检查与构建门禁结果

| 检查项 | 执行命令 | 结果 |
|---|---|---|
| 代码格式检查 | `cargo fmt --all -- --check` | **通过** |
| Workspace 类型检查 | `cargo check --workspace --locked` | **通过** |
| Clippy 严格静态检查（默认特性） | `cargo clippy --workspace --all-targets --locked -- -D warnings` | **通过** |
| Clippy 严格静态检查（故障注入特性） | `cargo clippy --workspace --all-targets --locked --features yugfs-core/fault-injection -- -D warnings` | **通过** |
| Release 构建（默认特性，不含故障注入） | `cargo build --release --locked` | **通过** |

### 3.2 自动化测试分层与各套件明细

- **默认特性全量测试（`cargo test --workspace --locked`）**：**113 passed, 0 failed, 12 ignored**
- **故障注入特性全量测试（`cargo test --workspace --locked --features yugfs-core/fault-injection`）**：**116 passed, 0 failed, 12 ignored**

各测试目标通过/忽略明细如下：

| Crate | 测试目标 | 默认特性（通过 / 忽略） | `fault-injection` 特性（通过 / 忽略） | 覆盖内容与忽略原因 |
|---|---|---:|---:|---|
| `yugfs` (CLI) | `unittests src/main.rs` | 2 / 0 | 2 / 0 | `volume recover` 与 `baseline recover`/`info --verify` CLI 参数解析 |
| `yugfs` (CLI) | `tests/contract.rs` | 5 / 0 | 5 / 0 | 全部 23 个子命令 JSON Schema Draft 2020-12 契约回归与退出码校验 |
| `yugfs` (CLI) | `tests/workspace.rs` | 2 / 5 | 2 / 5 | 2 项常规回归通过；5 项 ReFS 真实工作空间/Cargo 端到端用例（`real_workspace`、`real_cargo_incremental_verification`、`real_default_cached_cargo_verification`、`real_m3_and_enhancements`、`real_ops_stability_suite`）标记 `#[ignore]`（Tier 2） |
| `yugfs-core` | `unittests src/lib.rs` | 76 / 1 | 76 / 1 | 覆盖 storage、volume capacity/journal/recovery、workspace lifecycle/lease/prune-git、baseline integrity/recovery、profiles/BuildFacts；1 项真实 VHDX 重挂测试 `volume::tests::remount` 标记 `#[ignore]`（Tier 2） |
| `yugfs-core` | `tests/fault_injection.rs` | 2 / 0 | 5 / 0 | 默认特性验证 2 项 Release 零暴露与安全边界；启用 `fault-injection` 特性后运行 5 项覆盖 9 类故障、RAII 清理、卷/存储/工作空间联动故障注入测试 |
| `yugfs-core` | `tests/refs.rs` | 0 / 5 | 0 / 5 | 5 项 ReFS 实盘块克隆/分段/跨卷/稀疏文件/锁卷用例（`refs_tree`、`refs_segments`、`refs_cross_volume`、`refs_sparse_files`、`busy_volume_and_pinned_parent`）标记 `#[ignore]`（Tier 2） |
| `yugfs-core` | `tests/security.rs` | 2 / 1 | 2 / 1 | 2 项路径安全测试通过；1 项受限令牌访问已挂载受管 ReFS 卷用例（`restricted_token_works_on_mounted_managed_refs_volume`）标记 `#[ignore]`（Tier 2） |
| `yugfs-core` | `tests/storage.rs` | 11 / 0 | 11 / 0 | 存储引擎计划、复制、并发取消、暂存发布与异常清理回归 |
| `yugfs-core` | `tests/volume_recovery.rs` | 13 / 0 | 13 / 0 | 全阶段建卷日志中断、身份篡改、损坏记录/日志、用户数据保护与幂等恢复状态机测试 |
| **合计** | **9 个测试目标** | **113 / 12** | **116 / 12** | **0 failed** |

### 3.3 本机 ReFS 受管卷真机只读/预览实测结果

在已挂载的本机受管 ReFS 卷上执行无副作用只读/预览命令，结果符合预期：

| 实测命令 | 关键返回字段与观察结果 | 结论 |
|---|---|---|
| `yugfs doctor --json` | `currentVolume.fileSystem: "ReFS"`、`blockRefcounting: true`；`currentCapacity.risk: "ok"`；受管卷双侧容量评估 `risk: "ok"`，未触发低空间或膨胀告警 | 正常 |
| `yugfs volume recover --dry-run --json` | `dryRun: true`、`scanned: 1`、`skipped: 1`、`recovered: 0`、`manualRequired: 0`、`failed: 0`（已登记健康卷安全跳过，无悬挂操作日志） | 正常 |
| `yugfs workspace prune-git --dry-run --json` | `dryRun: true`、`pruned: false`、`candidates` 数量为 `0`（当前仓库无待修剪失效 Worktree） | 正常 |
| `yugfs baseline info <目标> --verify --json` | 针对升级前创建的旧版 Baseline（缺少 `contentDigest`），输出旧版基线兼容告警（`legacyDigestMissing: true`），同时目录身份与元数据核验通过 | 兼容逻辑符合预期 |

---

## 4. 剩余风险、边界说明与待授权实验

1. **未执行需显式授权的大容量 VHDX 建卷/卸载测试**：本轮未在真实宿主机上执行新建大容量动态 VHDX、强杀真实建卷进程或分离/压缩正在使用的受管卷等破坏性实盘操作；对应 12 项 Tier 2 `#[ignore]` 硬件测试在 CI（NTFS Runner）上同样仅输出审计清单，不用 mock 替代真机验收。
2. **非原子目录快照边界**：ReFS 递归块克隆本身不提供 OS 级原子目录快照；直接继承工作树或创建 Baseline 仍依赖调用方停写（`--source-stable`）、活跃构建锁检查与采集前后树签名复核。
3. **外部进程并发与只读属性边界**：协作式 Lease 与构建锁探测仅对接入 `yugfs` 的调用方与已知构建锁文件生效，无法阻止任意未接入的同权限外部进程并发读写工作空间；Baseline 的 `FILE_ATTRIBUTE_READONLY` 属性可防普通外部误写，但不替代 OS 权限隔离（同权限进程仍可主动清除只读属性后再改写，此时依赖读取前的 SHA-256 内容完整性校验拦截）。
4. **Windows 与 ReFS 版本覆盖范围**：当前真机主要验证 Windows 11 Build 22631；尚未在 Windows 11 24H2 / 25H2、不同 ReFS 版本或独立标准用户登录会话下完成全量回归。
5. **待用户显式授权的专项实验清单**：大容量动态 VHDX 建卷与重启重挂全链路复测、离线 `Optimize-VHD` 空间回收实测、真实断电与磁盘写满并发写入持久性测试、长周期多轮工作空间/基线轮换 VHDX 膨胀趋势观测（统一登记于 [roadmap.md](../roadmap.md#5-待补充验证与需用户显式授权的专项实验清单) 跟踪）。
