# YuG-Agents-FS 功能清单

> 当前版本状态：已完成 **M1 存储引擎与受管卷**、**M2 工作空间与 Project Profiles**、**M3 不可变 Baseline 与生命周期恢复**，以及 **M4 安全加固与工程质量完善**（工作空间安全删除与协作式租约、受限 Git 清理、Volume Operation Journal 与异常恢复、双侧容量预检与 VHDX 膨胀监控、Baseline 内容完整性校验与只读保护、BuildFacts 事实模型增强、核心模块拆分、统一故障注入框架、正式 CLI JSON Schema v1 契约与 Windows CI）。<br>
> 目标平台：Windows 11 + ReFS（受管动态 VHDX 目录挂载或本地 Dev Drive）。

---

## 1. 模块能力总览

### 1.1 Storage Engine（底层存储与块克隆）

| 功能项 | 状态 | 说明 |
|---|---|---|
| **ReFS 能力探测 (`probe` / `inspect_volume`)** | 已实现 | 基于真实卷 GUID、文件系统类型、簇大小与 `FILE_SUPPORTS_BLOCK_REFCOUNTING` 判断能力，不依赖盘符或 OS 版本猜测 |
| **同卷写时复制块克隆 (`FSCTL_DUPLICATE_EXTENTS_TO_FILE`)** | 已实现 | 精确按实测簇大小（如 4 KiB）分整簇克隆与尾部显式读写，支持 1 GiB 分段大文件与精确 EOF |
| **四种存储模式** | 已实现 | `clone`（默认，整簇克隆+小文件/尾部读写；有数据但零共享时拒绝）、`clone-only`（禁止任何文件数据读写）、`copy`（显式独立复制，可跨卷）、`auto`（预检能力受限时整批切换并报告原因） |
| **普通稀疏文件支持** | 已实现 | 保留 `FILE_ATTRIBUTE_SPARSE_FILE` 与空洞布局，精确分离 `sparseHoleBytes`，删源后数据一致 |
| **只读预览与统计 (`plan` / `--dry-run`)** | 已实现 | 单线程完整扫描，无副作用，精确返回逻辑量、预计克隆量、显式读写量、空洞量、阻断原因与计划内存 |
| **并发控制与取消** | 已实现 | `Engine` 实例级共享线程预算（默认最多 8 线程，受逻辑 CPU 与任务量约束），支持 `CancelToken`、控制台 `Ctrl+C` / `Ctrl+Break` 与进度回调 |
| **暂存与安全发布** | 已实现 | 同级独占临时对象校验通过后不覆盖重命名发布；发布前失败/取消自动清理归属临时对象，发布后取消保留成果 |
| **路径安全与特殊文件拦截** | 已实现 | 逐级句柄锚定防换链，拒绝目标已存在、同源/双向嵌套、路径穿越、设备名、ADS、显式/受保护 DACL、压缩/加密/完整性流、未知重解析点 |
| **安全树内容摘要与只读保护原语** | 已实现 | 基于安全句柄遍历计算流式 SHA-256 树内容摘要（支持受控内部 Junction 校验）及递归设置/解除 `FILE_ATTRIBUTE_READONLY`，支撑 Baseline 防篡改 |
| **受控目录多硬链接 CoW 拆分** | 已实现（限定范围） | 仅对受控 Cargo `target` / `--target-dir` 与 NSH `target` 验证树内闭环多硬链接并按 CoW 拆分为独立单链接副本；树外硬链接及其他场景仍严格拒绝 |
| **统一测试专用故障注入机制** | 已实现（仅测试/特性） | 9 类故障模型与线程局部 RAII `FaultGuard`，仅在 `#[cfg(any(test, feature = "fault-injection"))]` 编译；默认与 Release 构建零编译、不读环境变量、无运行期后门 |

### 1.2 Volume Manager（Windows 原生受管工作卷）

| 功能项 | 状态 | 说明 |
|---|---|---|
| **受管动态 VHDX 创建 (`volume create`)** | 已实现（需管理员） | Rust 直调 Win32 + WMI（零外部脚本）：宿主 NTFS 容量预检 → 获取宿主互斥锁 → 持久化建卷操作日志 → 创建动态 VHDX → 初始化 GPT → 分区 → 格式化 ReFS → 目录挂载至 `<宿主目录>\yugfs.volume` → 核验并原子登记；支持 `--auto-mount` 一步注册开机自动挂载 |
| **持久化操作日志与宿主互斥锁** | 已实现 | 在 `<YUGFS_HOME>/journals/<operationId>.json` 原子记录建卷全阶段意图与对象身份，在 `<YUGFS_HOME>/locks/` 以 `LockFileEx` 防止同宿主目录并发建卷/恢复竞争 |
| **受管卷异常恢复 (`volume recover`)** | 已实现（完整核验需管理员） | 只读诊断 + 安全幂等恢复：扫描正式登记、操作日志与无日志受管布局挂载卷，实时交叉核验 8 项对象身份与 ReFS 块克隆能力；仅清理建镜像前过期日志或为已验证一致的已挂载卷补写正式登记，其余一律 `manual_required`，绝不自动删除 VHDX、重格/重分区或强卸 |
| **双侧容量预检与 VHDX 膨胀检测** | 已实现 | 统一评估 ReFS 卷内空间（阻断 `< 512 MiB` / 告警 `< 5 GiB`）、宿主 NTFS 剩余空间（阻断 `< 1 GiB` / 告警 `< 10 GiB`）及 VHDX 膨胀比（`bloatRatio` / `reclaimableEstimateBytes`），已接入 `doctor`、`volume create`、`workspace create`、`baseline create` 与 `baseline apply` |
| **卷清单与详情 (`volume list` / `volume info`)** | 已实现（普通用户可用） | 列出受管镜像与本机可用 ReFS 卷，区分虚拟容量、ReFS 可用空间、VHDX 宿主分配、宿主剩余空间与开机自动挂载状态 |
| **重启后安全重挂 (`volume mount`)** | 已实现（需管理员） | 核验 `VirtualDiskId`、卷 GUID、磁盘区段与挂载入口身份后恢复目录挂载，绝不重新初始化或格式化；支持 `--home` 显式指定登记目录 |
| **开机自动挂载 (`volume automount`)** | 已实现（开关需管理员，状态普通用户可读） | 原生调用 Windows Task Scheduler 2.0 COM 注册 `\YuG-Agents-FS\Mount-<id>`，以 `SYSTEM` 最高权限开机静默执行 `yugfs.exe volume mount <id> --home <登记目录>`（支持电池开机、失败重试与普通用户状态查询） |
| **独立登记目录 (`YUGFS_HOME`) 与脱挂保护** | 已实现 | 默认登记在 `%LOCALAPPDATA%\YuG-Agents-FS`，支持环境变量覆盖；挂载脱落或入口被替换时立即阻断操作，即使 `auto` 模式也不回写宿主盘 |

### 1.3 Workspace Manager（Git 工作空间与生命周期）

| 功能项 | 状态 | 说明 |
|---|---|---|
| **管理根初始化 (`init` / 自动初始化)** | 已实现 | 按实际卷身份登记集中管理根（默认卷入口下 `.yug`），支持 `yugfs init --root <同卷目录>` 自定义；拒绝管理根与主仓嵌套 |
| **原生 Git Worktree 创建 (`workspace create`)** | 已实现 | 支持 `--from`（默认 HEAD detached）、`--branch`、`--new-branch`、`--name`、`--path`；保留原生 Git 隔离语义，不带入未提交修改；创建前执行双侧容量预检 |
| **四种工作空间模式** | 已实现 | `standard`（默认，仅检出源码）、`lightweight`（要求同卷 ReFS 块克隆）、`cached-copy`（显式独立复制）、`auto`（按授权放弃可选缓存或 `--allow-copy`） |
| **两种缓存来源** | 已实现 | 支持从已发布的不可变 `--baseline <id>` 继承（自动校验基线完整性），或从已停写干净工作树 `--source <path> --source-stable` 直接继承 |
| **查询与状态详情 (`workspace list` / `workspace info`)** | 已实现 | 查看工作空间状态、分支、路径、继承记录、`usageState`、活跃租约、活跃构建锁、`headPreservation`、已跟踪/未跟踪/未知忽略文件计数及样本 |
| **安全删除保护 (`workspace remove`)** | 已实现 | 仅按登记 ID/名称定位并核验仓库、Git 登记、实际卷与目录身份；非 `--force` 默认拦截未提交修改（`DIRTY_WORKSPACE`）、未登记忽略文件与受管缓存内敏感文件（`UNKNOWN_IGNORED_FILES`）、未保存 detached HEAD 提交（`UNSAVED_COMMITS`）、活跃租约（`WORKSPACE_IN_USE`）、活跃构建锁（`FILE_IN_USE`）与 Git 锁（`WORKSPACE_LOCKED`），并核验受管缓存对象身份 |
| **协作式外部租约 (`workspace lease`)** | 已实现 | 支持 `acquire`、`release`、`list`，供上层编排器或 Agent 会话声明占用；CLI 租约基于 PID 存活性判定，Rust 库 `WorkspaceLease` RAII 句柄同时持有 OS 文件锁；进程异常退出后自动识别为过期 |
| **受限仓库级 Git 清理 (`workspace prune-git`)** | 已实现 | `remove`/`recover` 绝不静默调用 `git worktree prune`；需先执行 `workspace prune-git --dry-run` 核查候选是否含外部/离线 Worktree（`managedByYugfs`），确认后再显式 `--yes` 执行 |
| **异常恢复 (`workspace recover`)** | 已实现 | 识别因 `Ctrl+C` 或进程崩溃遗留的半成品工作空间与暂存目录，安全清理归属残留，保护 `Ready`、持锁/持租约或含未提交成果的空间；存在损坏记录时暂停孤立临时清理 |
| **跨权限文件锁与防误删边界** | 已实现 | 支持管理员与非管理员进程间协同加锁；拦截跨项目嵌套工作空间、同名重建、路径互换、子目录外链等破坏性场景；核心已拆分为 `workspace/lifecycle/*` 单一职责子模块 |

### 1.4 Baseline Manager（不可变缓存基线）

| 功能项 | 状态 | 说明 |
|---|---|---|
| **发布不可变基线 (`baseline create`)** | 已实现 | 执行双侧容量预检，从可信、已停写来源将验证后的任务缓存块克隆或复制到独立基线目录，记录 `BuildFacts`、树签名、流式 SHA-256 内容摘要与文件数；发布后自动设置 `FILE_ATTRIBUTE_READONLY` 只读属性 |
| **内容完整性校验与防篡改 (`baseline info --verify`)** | 已实现 | 支持主动深度校验与读取/派生/注入前自动复核，检测内容改动、文件数变化、结构篡改与事后非法硬链接，发现篡改立即返回 `BASELINE_TAMPERED`；旧版无摘要基线向后兼容并发出显式告警 |
| **读锁与防并发删除** | 已实现 | 工作空间读取基线期间自动持共享读锁；有活跃读锁时拒绝删除该基线 |
| **查询与详情 (`baseline list` / `baseline info`)** | 已实现 | 查看基线 ID、名称、来源 Commit、任务列表、状态（含 `tampered`）、只读保护标志、不可变性边界说明、存储统计与 `BuildFacts` |
| **清理与淘汰 (`baseline remove` / `baseline prune`)** | 已实现 | 支持单个安全删除及按 `--keep N` 保留最新 N 份基线并回收旧版本（均支持 `--dry-run`，自动解除自身只读属性后安全清理） |
| **外部 Worktree 缓存注入 (`baseline apply`)** | 已实现 | 面向外部工具（如 T3 Code）已建好的同卷 Git Worktree 一键水合 Baseline 缓存；支持单跳受限 Junction 解析、`--match exact\|compatible`、`--if-missing skip`、双侧容量预检、内容完整性校验、ReFS 卷内并发锁与幂等 `alreadyApplied` |
| **残缺基线恢复 (`baseline recover`)** | 已实现 | 识别并清理未完成发布的残缺基线与暂存目录；核心已拆分为 `workspace/baseline/*` 单一职责子模块 |

### 1.5 Project Profiles 与配置系统

| 功能项 | 状态 | 说明 |
|---|---|---|
| **多项目与混合仓库自动发现** | 已实现 | 从目标 Git 提交树无副作用扫描子项目、包管理器与工作区关系，不执行任何仓库脚本 |
| **完整 `.yug-workspace.toml` 支持** | 已实现（需 `--trust-config`） | 支持 `[workspace]`、`[storage]`、`[baseline]`、`[exclude]` 与 `[[task]]`（含 `exclude`、`compatibility`、`activity`、自定义 Cargo `--target-dir`） |
| **BuildFacts 事实模型与兼容性策略** | 已实现 | 显式区分事实来源可信度（`FactProvenance`: `observed` / `declared` / `suggested` / `unknown`），防建议值冒充已验证事实；记录缓存根目录语义（`CacheRootSemantics`）、各技术栈独立跨提交复用层级（`ReuseTier` / `StackCompatibilityPolicy`），并过滤含敏感凭据关键字的值 |
| **活跃构建探测** | 已实现 | 探测受管写锁与 `.cargo-lock`（含 `target/debug/.cargo-lock` 等 profile 锁及自定义 `--target-dir`） |
| **安全路径硬拒绝** | 已实现 | `.git`、`.env*`、密钥/凭据路径、路径逃逸与受控 Git 源码冲突永远硬拒绝，配置文件不可覆盖 |
| **受控 pnpm 依赖树恢复** | 已实现（需显式声明） | 在受信任配置显式声明 `inherit = ["node_modules"]` 时，支持工作树直传与 Baseline 封存两种链路，自动重建内部与跨子包目录 Junction 并修正 `.modules.yaml` / `.pnpm-workspace-state-v1.json` 路径 |

### 1.6 CLI、正式 Schema 契约、Rust Library 与 CI

| 功能项 | 状态 | 说明 |
|---|---|---|
| **统一 JSON 输出与正式 Schema 契约（v1）** | 已实现 | 全部 23 个子命令支持 `--json`，stdout 仅输出单个版本化 JSON 对象（`schemaVersion: 1`），进度与诊断走 stderr；提供 Draft 2020-12 正式文件 [schemas/yugfs-cli-v1.schema.json](../schemas/yugfs-cli-v1.schema.json) 并由 `crates/cli/tests/contract.rs` 持续回归校验 |
| **环境与运维诊断 (`yugfs doctor`)** | 已实现 | 一键输出当前卷能力与容量评估、权限状态、线程上限、Git 版本、所有已登记受管卷的挂载/容量/膨胀比/开机自动挂载状态，以及未清理建卷操作日志提醒 |
| **Windows CI 自动化流水线** | 已实现 | `.github/workflows/ci.yml` 在 `windows-latest` 执行 `cargo fmt --check`、`cargo check --locked`、默认与 `fault-injection` 双特性 `cargo clippy -D warnings`、Tier 1 单元测试/安全/卷恢复/故障注入/契约回归、Tier 2 ReFS `#[ignore]` 测试审计清单与 Release 构建 |
| **独立 Rust Library (`yugfs-core`)** | 已实现 | 与 CLI 共享全部策略与实现，同步接口无需异步运行时，不暴露底层 Win32 句柄细节 |

---

## 2. 技术栈支持矩阵

| 优先级 | 技术栈 | 自动识别证据 | 默认策略 | 缓存继承与跨提交策略 | 当前验证状态 |
|---|---|---|---|---|---|
| **P0** | **Rust（官方 Cargo）** | `Cargo.toml`、`Cargo.lock` | `standard`；推荐配合 Baseline `lightweight` | 支持 `target/` 及自定义 `--target-dir`，自动 CoW 拆分树内闭环多硬链接；`--match compatible` 允许锁/平台/配置一致时跨提交复用 | 已在 43 crate 真实项目与 `build.rs` 工作区验证增量命中与并发隔离 |
| **P0** | **Rust（`huacnlee/cargo`）** | 同上 | **`standard`**（推荐） | 无需继承本地 `target/`，直接利用 `$CARGO_HOME/targets/` 原生共享 | 已在 43 crate 真实项目验证 134 ms 首次热编与双空间真并发 |
| **P0** | **NSH** | `scripts/nsh.mjs` 等 | 显式选择 `lightweight` | 支持受控根 `target`、`.nsh/out`、`.nsh/rust-describe`；`--match compatible` 允许锁/平台/配置一致时跨提交复用 | 已完成策略接入与 M0 构建对照；真实完整 `package` 链路待补测 |
| **P0** | **Node / npm** | `package.json`、`package-lock.json` | `standard`；可选显式继承 `node_modules` | 默认排除 `.vite`、`.cache`，保守限定同提交严格复用，继承后输出人工核实提示 | 已验证受控同锁项目；原生扩展/生命周期脚本变化需重装 |
| **P0** | **.NET** | `.csproj` / `.sln` / `.slnx` | **`standard`** + 原生 `dotnet restore/build` | 拒绝整树继承 `bin/`、`obj/`，保留 NuGet 全局缓存；保守限定同提交复用 | 已在真实多工作空间并发改码编译验证通过 |
| **P1** | **pnpm Workspace** | `pnpm-lock.yaml`、`pnpm-workspace.yaml` | 默认建议 `standard` + 原生 `pnpm install` | 受信配置显式声明 `inherit = ["node_modules"]` 时启用内部 Junction 重建与元数据路径修正；限定同提交严格复用 | 已在合成工作区直传与 Baseline 两条链路验证零源路径残留 |
| **P1** | **Yarn / 前端框架缓存** | `yarn.lock`、Vite/Next/Angular 依赖 | `standard`（框架缓存默认关闭） | 暂不默认开启继承，提供建议命令 | 待实测扩展 |
| **P2** | **Maven / Gradle / Python / CMake / Go** | `pom.xml`、`build.gradle*`、`pyproject.toml`、`CMakeLists.txt`、`go.mod` | `standard`（自动发现 + 建议命令） | 默认 `cold-build`，不开放自动缓存继承 | 仅自动发现与建议动作 |

---

## 3. 明确安全边界与非目标

- **同卷部署约束**：当前版本的 Workspace 与 Baseline 要求主项目、缓存来源、基线、暂存区和所有 Worktree 位于**同一支持块克隆的 ReFS 卷**（工具自身全局缓存如 `~/.cargo`、NuGet 全局包不受此限）。`standard` 模式脱离 ReFS 强依赖（支持 NTFS 等常规卷）的解耦架构已完成设计，将在后续独立里程碑落地。
- **非安全沙箱与外部进程并发边界**：工作空间隔离文件数据与构建产物，不隔离同权限进程的跨目录访问；协作式 Lease 与构建锁探测仅覆盖接入 `yugfs` 的调用方及已知锁文件，无法拦截任意未接入外部进程；Baseline 的 `FILE_ATTRIBUTE_READONLY` 属性仅防普通误写，不替代 OS 权限隔离。仅用于**可信、可丢弃的本地仓库与配置**。
- **非原子目录快照**：ReFS 递归块克隆没有 OS 级目录原子快照保证；直接继承或发布基线仍依赖 `--source-stable` 声明、活跃构建锁检查与采集前后树签名复核，高频并发场景请使用不可变 Baseline。
- **受管卷恢复非破坏性边界**：`volume recover` 绝不自动删除 VHDX、绝不重新格式化或重新分区、绝不强制卸载、绝不自动覆盖或删除损坏记录与操作日志，也不提供卷删除、扩容或在线压缩命令（离线压缩请遵循 [运维手册](guides/operations.md)）。
- **不负责上层编排与构建**：不内置 Agent 调度器、GUI、后台常驻服务、远程缓存、自动提交/合并或自动执行仓库构建脚本。
