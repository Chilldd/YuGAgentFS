# YuG-Agents-FS · 通用轻量化工作空间引擎

> 状态：M1 开发基线 v0.15 · 2026-12-24  
> 定位：面向 Coding Agent 和本地开发者的 Lightweight Workspace Engine  
> 目标读者：项目开发者、Codex 等 Coding Agent  
> 当前阶段：M0 已完成主要对照和原型验证，可启动 M1 的受限开发。严格路径安全、跨进程崩溃恢复与真实卷故障仍有验收缺口。尚未开发正式产品。

开发入口为 [M1 交接清单](m1-handoff.md)、[存储引擎](../../design/storage-engine.md)和[工作卷管理](../../design/volume-manager.md)。跨栈设计与证据见 [Project Profiles 与计划合并](../../design/project-profiles.md)、[支持矩阵与验收](m0-validation-plan.md)、[跨栈实测](../experiments/cross-stack.md)、[设备写入](../experiments/device-writes.md)。

M0 依据包括[原始证据审计](../experiments/audit.md)、[受控构建](../experiments/cache-control.md)、[文件语义](../experiments/clone-correctness.md)、[一致性与恢复](../experiments/consistency-recovery.md)、[性能](../experiments/performance.md)、[模块与决策](../experiments/decision-log.md)。[复跑说明](../../../benchmarks/README.md)列出历史批次。

## 1. 项目背景与目标

在 Windows 环境中使用多个 Coding Agent 并行开发时，Git Worktree 可以隔离源码、HEAD 和 Index，但默认不会继承原工作目录的依赖及构建产物。对于 Rust、NSH 等构建体量较大的项目，重复编译、磁盘占用及并行构建的内存压力显著影响开发效率。

YuG-Git 的原始项目约 37.76 GiB、44,667 个文件，其中根 `target/`、`.nsh/`、扩展模块的构建产物占绝大部分空间。因此，优化重点应当是构建缓存的低成本继承，而不是重新实现 Git 的源码管理机制。

项目面向单仓多项目、前后端混合和 Monorepo。操作系统提供文件数据共享和独立写入，Git 提供版本与源码，构建工具判断产物有效性。引擎决定哪些可信状态可以交给哪个任务，负责工作空间和基线的生命周期。完整工作空间指源码与所选任务的必要条件齐备。仅完成检出时应明确列出待安装和待还原项，不承诺直接可运行。

**MVP 已确认只支持同卷部署**。主项目、参与继承的缓存、Baseline（如使用）、临时发布目录和所有 Worktree 必须位于同一个支持块克隆的 ReFS 卷，分别使用独立目录。主项目可以放在现有 ReFS 卷或受管卷内。VHDX 宿主文件、卷管理记录、构建工具自行管理的全局缓存不受此限制。首版不迁移项目，不提供跨卷基线导入。

### 1.1 产品目标

- 通过 Git 原生 Worktree 保证目标分支或 Commit 的源码正确性。
- 利用文件系统写时复制能力，使多个工作空间共享未修改的物理数据块，写入及删除彼此独立。
- 继承已完成构建的缓存，交由原构建工具判断是否需要重新编译。
- 支持多个 Agent 独立创建、构建、提交及释放工作空间。
- 提供独立 CLI 与 Rust Library；YuG-Git、YuG-Loop 等上层应用可以集成，但本项目不依赖它们。
- 输出可供程序解析的能力、状态、错误和实际执行统计。

### 1.2 非目标

初版使用 Windows 原生卷挂载能力，仅在用户显式请求创建工作卷时初始化新建的动态 VHDX。初版不实现自定义文件系统驱动、CAS/CDC、版本系统、分布式存储、远程缓存、自研编译缓存、动态插件、Agent 调度器、安全沙箱或 GUI。文件系统级 Checkpoint、Diff、Restore 留待后续评估。

工作空间的文件独立性不等于安全隔离：同一用户权限下的 Agent 仍可能访问其他目录。Git 对象库、refs、部分 Git 配置等也仍由原生 Worktree 共享。

## 2. 已有实验依据

本节保留两份 AGY 报告的历史口径。已核查脚本、源码和原始 JSON。阶段 2 为抽样哈希，强杀只校验一个大目录样本，完整目录 44,424 文件含 560 空文件。旧表 MB/GB 按脚本解释为 MiB/GiB。与本轮实测不一致时以第 9 节链接的审计及新对照为准。

### 2.1 环境

| 项目 | 已报告环境 |
|---|---|
| Windows | Windows 11 Home 23H2，Build 22631 |
| CPU / RAM | i5-14400F（10C/16T），15.83 GB RAM |
| 原始项目 | `D:\WorkSpace\YuG\nsh\yug-git`，固定 Commit `af51d362a49303d2afeee24e391f9751043af26d` |
| 实验卷 | `R:`，ReFS 3.10，4 KiB 簇，100 GB 动态 VHDX Dev Drive |
| VHDX | `D:\Temp\refs-poc-devdrive.vhdx` |
| 官方 Cargo | 1.97.0，Rust 1.97.0 |
| 额外缓存工具 | PATH 中存在 huacnlee/cargo 0.103.0-5（报告显示 Cargo 1.102.0）；sccache 已安装，是否生效仍需确认 |

### 2.2 已报告的关键结果

| 实验 | 结果 | 适用边界 |
|---|---|---|
| 1.54 GB 数据，2,028 文件 | 普通 Robocopy 2,385.56 ms；8 线程 Win32 块克隆 208.60 ms；2,027 非空文件克隆成功、1 空文件、0 回退，SHA256 通过 | Windows 23H2，三次中位数 |
| 连续克隆三份 1.54 GB 数据 | 每份 202–233 ms，三份物理净增量约 40.12 MB | 稀疏预分配优化之后 |
| 写入、截断、替换、删除、删除源目录 | 测试均通过，克隆文件数据独立 | 不代表权限沙箱 |
| 原生 Git Worktree + 缓存克隆 | Git 操作、跨分支源码检出及提交隔离通过 | 不应采用跨 Commit 的全目录复制 + read-tree |
| Rust 扩展构建，156 crates | 普通 Worktree 首次构建 60.70 s；继承普通复制 8.49 s；继承 ReFS 8.51 s；仅重编 2 个 crate | 官方 Cargo 被明确选用，但 wrapper/global cache 尚未完全排除 |
| Rust 扩展创建及构建后空间增量 | Standard 1,981.79 MB；普通复制 1,693.13 MB；Lightweight 363.30 MB | ReFS 卷内空间差值；不含未统计的其他卷缓存 |
| 完整 NSH 构建缓存继承 | 37.79 GiB / 44,086 文件，创建 4.48 s，首次 `node scripts/nsh.mjs build` 8.51 s，合计约 457 MB 增量 | 真实 build，不等于完整 package 或发布流程；实际 Cargo 调用链待核实 |
| 完整 37.75 GiB 目录克隆 | 8 线程中位数 6.389 s，216.69 MB 增量；16 线程单次 5.249 s，159.06 MB 增量 | 普通复制 125.5 s 为 D:→R: 跨卷数据，仅供参考 |
| 多 Agent 模拟 | 三工作空间创建 1.285 s；修改、构建、提交合计 12.34 s；删除后回收 99.65% | Rust 扩展模拟，非完整 NSH 三并发 |
| 失效边界 | Rust 跨分支、依赖 feature、RUSTFLAGS、工具链变化均按预期重编 | 仅已测案例；不保证所有构建系统的缓存语义 |
| 源构建并发 | 出现 ERROR_FILE_NOT_FOUND(2) / ERROR_PATH_NOT_FOUND(3)，测试中的 Cargo 能恢复 | 不保证其他缓存工具自愈，存在一致性风险 |
| 中途强杀 | 残留 7,142 个半成品文件，源数据完好 | 需要正式恢复协议 |
| 15 轮生命周期 | ReFS 卷内净增量 0.86 MB，宿主动态 VHDX 增长 480 MB | 短期循环，不代表长期无泄漏；宿主容量仍需监测 |

### 2.3 已确定的技术判断

1. ReFS 块克隆具有明确的存储收益；不需要重新实现文件系统。
2. 构建加速来自缓存继承，ReFS 降低了继承缓存的时间及空间成本。不能将普通复制同样获得的缓存命中归因于 ReFS 本身。
3. 原生 Git Worktree 应负责源码检出；仅对白名单依赖和构建产物使用块克隆。全目录克隆可能把未提交修改、其他分支文件带入新工作空间。
4. Windows 23H2 的实测 Robocopy 未启用块克隆且不支持 `/NOCLONE`，故正式实现优先直接使用 Win32 API，不依赖 Robocopy 的版本行为。
5. 禁用 wrapper 的官方 Cargo 扩展对照中，Standard 重编 156 包，普通复制与块克隆均为 2 包。core 对照中 fork 热缓存无继承也全部 Fresh，sccache 的热 Standard 命中 24 次。不得将工具自身收益重复计入继承。
6. 当前技术证据足以开展设计及实现，但尚不适合宣布生产级可靠性。

## 3. 系统架构

### 3.1 分层

```mermaid
flowchart TD
    A[YuG-Git / YuG-Loop / Agent / Human] --> B[CLI / Rust Library]
    B --> W[Workspace Manager]
    B --> V[Volume Manager]
    W --> V
    V --> S[Storage Engine]
    W --> G[Git Adapter]
    W --> P[Project Profiles]
    W --> R[Lifecycle / Recovery]
    W --> L[Baseline Manager]
    W --> S[Storage Engine]
    B --> S
    L --> S
    S --> F[Windows ReFS Backend]
    S --> C[Standard Copy Backend]
    S -. Future .-> X[Linux Reflink / macOS APFS]
```

箭头表示调用。旧设计由继承策略直接触发基线与存储，容易把工具规则带入执行。现在只传递数据，边界如下。

| 模块 | 输入与职责 | 输出和禁止事项 |
|---|---|---|
| Git Adapter | 解析目标 OID、检查候选与目标树冲突，原生 Worktree 增查删、检出、验证独立 HEAD 和 Index | 返回 Git 事实，不解释缓存含义 |
| Project Profiles | 按子项目和任务解释命令、工具、输出、全局缓存、锁和兼容性，合并声明 | 输出候选及理由，不创建目录或选择具体平台 API |
| Workspace Manager | 协调 Git、Profiles、Baseline 和存储能力，选择版本、冻结计划、管理租约和日志 | 按统一动作执行、恢复并发布，不内置 Cargo/npm/MSBuild 分支 |
| Baseline Manager | 管理不可变版本、来源清单、读写租约与退休，通过 Storage 生成版本 | 保存不透明任务摘要，不自行解释锁文件，不允许在基线上构建 |
| Volume Manager | 创建、查看、挂载受管工作卷，核验挂载身份，调用 Storage 探测能力 | 返回已验证的卷根与身份，不接管用户已有卷，不执行文件继承 |
| Storage Engine | 对受限源和不存在的目标探测能力、复制、克隆、处理属性、并发、取消、清理和统计 | 不认识 Git、语言、Agent 或构建工具，不管理虚拟磁盘 |
| CLI 与 Rust Library | 同一用例入口，支持独立目录操作与工作空间操作 | JSON 与进度分流，不重复策略逻辑 |

### 3.2 M1 仓库结构

**已确认**。采用 Cargo Workspace，包含 Core 库和 CLI 可执行程序两个 crate。CLI 单向依赖 Core，其他 Rust 应用可以直接引用 Core，无需引入命令行解析依赖。以下是 M1 开发时的目标布局。

```text
yug-agents-fs/
  Cargo.toml
  crates/
    core/
      Cargo.toml
      src/
        lib.rs
        storage/  # 能力探测、复制与克隆、文件语义、后端
        volume/   # 工作卷创建、查询、目录挂载与身份核验
    cli/
      Cargo.toml
      src/main.rs # 参数解析、调用 Core、展示结果和退出码
  benchmarks/     # 可重复的基准脚本与实验工具
  docs/           # 设计、实验与使用文档
```

安全检查、存储策略、并发预算和清理规则只在 Core 实现。Git、Baseline、Profiles 和 Workspace 到对应阶段再作为 Core 内部模块加入，不预建空模块。实验脚本和夹具独立存放，不作为运行时依赖。

### 3.3 M1 工作卷管理

**已确认**。M1 的存储和卷管理由 Rust 直接调用 Windows 原生接口。CLI 与库共用实现，运行时不调用 PowerShell、DiskPart 或其他外部磁盘工具。系统能力缺失、权限不足或无法确认目标身份时停止并报告原因，不切换到脚本。此限制针对产品运行时，保留现有实验脚本。

**本机已验证的接口路线**。采用 [CreateVirtualDisk](https://learn.microsoft.com/en-us/windows/win32/api/virtdisk/nf-virtdisk-createvirtualdisk) 与 [AttachVirtualDisk](https://learn.microsoft.com/en-us/windows/win32/api/virtdisk/nf-virtdisk-attachvirtualdisk) 创建和附加虚拟磁盘。初始化及分区后，通过 Windows 存储管理接口 [MSFT_Volume.Format](https://learn.microsoft.com/en-us/windows-hardware/drivers/storage/format-msft-volume) 格式化 ReFS，再通过 [SetVolumeMountPointW](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-setvolumemountpointw) 关联目录。每个写入阶段都要能追溯到本次新建的虚拟磁盘。其他 Windows 版本能否完成全流程仍需实测。

受管工作卷默认挂载到目录，不要求独立盘符。例如在宿主 NTFS 目录 `D:\YuG-Workspaces` 下，`storage.vhdx` 是动态虚拟磁盘文件，`metadata\` 保存卷身份与挂载位置，`volume\` 是 ReFS 入口。主项目、基线和工作空间均位于入口内。用户已有的可用 ReFS 卷也可直接使用。

- **创建**。一次显式请求完成新建、初始化、格式化为 ReFS、目录挂载和能力验证。仅允许格式化能证明由本次操作新建的空白虚拟磁盘。拒绝覆盖已有文件、占用非空入口或修改现有分区。失败报告阶段和残留，不自动重新格式化。
- **查看**。列出受管卷和可用 ReFS 卷，显示挂载状态、实际卷身份、块克隆能力，区分虚拟容量、卷内可用空间、VHDX 宿主占用和宿主剩余空间。未挂载时不可用指标标为未知。
- **挂载**。允许显式恢复已登记的受管卷。入口缺失、脱挂、指向其他卷或能力不符时停止受管工作空间操作。即使选择 Auto，也不能向宿主目录写入。首版不提供卸载、扩容、压缩、删除或开机自动挂载。

M0 使用独立盘符。[原生工作卷实验](../experiments/native-volume.md)已在本机管理员环境验证上述接口、无盘符访问、进程退出后继续使用和 6 轮安全重挂。使用 VirtualDiskId 配合卷 GUID、实际磁盘区段和挂载路径核验身份。直接分离曾导致重挂后内容不一致，禁止在错误清理时强制分离。剩余[专项验证](m0-validation-plan.md#工作卷目录挂载专项验证)通过后再对外启用。

## 4. Storage Engine

M1 独立交付 CLI 与 Rust Library。单文件与目录克隆都只允许新建尚不存在的目标路径。父目录可以存在，目标本身即使是空目录也拒绝。首版不合并、不覆盖。

详见 [M1 存储引擎详细设计](../../design/storage-engine.md)。本节保留跨模块约定，具体执行流程、验收用例和待确认的实现选择在详细设计中维护。

### 4.1 接口职责

M1 通过可复用的 `Engine` 实例提供同步 Rust 接口，内部共享并发预算。调用方可用 `probe` 查询能力，单文件与目录共用 `clone_path` 链式请求。用 `plan()` 只读预览或直接用 `run()` 执行，按需传入存储模式、进度回调和取消令牌。库返回结构化结果，CLI 负责展示和序列化。详见[库接口示例](../../design/storage-engine.md#3-内部分工与接口草案)。

能力探测返回实际卷标识、文件系统类型、簇大小、块引用计数能力、源/目标是否同卷、预计可用空间以及明确的不支持原因。不能只依据盘符名称或 Windows 版本判断。

### 4.2 Windows ReFS 后端

M1 独立存储 CLI 默认 Clone，详见[存储模式与验收](../../design/storage-engine.md)。Workspace 和 Baseline 在选择存储模式之前检查同卷部署条件。创建 Worktree 或发布基线前，按实际卷身份核对源和目标父目录。跨卷、卷身份不明或非 ReFS 时报告冲突路径与原因，停止操作。Standard、CachedCopy 和 Auto 均不能绕过此检查。

- 通过 `GetVolumeInformationW` 等 API 检测 `FILE_SUPPORTS_BLOCK_REFCOUNTING`，结合真实卷标识及小型探针验证；支持能力标志不保证所有文件都能克隆。
- 使用 `DeviceIoControl` + `FSCTL_DUPLICATE_EXTENTS_TO_FILE`；审查 `DUPLICATE_EXTENTS_DATA`、句柄权限、长度限制、对齐及 EOF 语义。
- PoC 使用 `FSCTL_SET_SPARSE(true)` → `SetEndOfFile` → 块克隆 → `FSCTL_SET_SPARSE(false)` 避免临时空间尖峰。正式实现必须针对原本稀疏的文件、尾部非对齐、错误中断、不同完整性设置等验证，不应无条件清除源本应具有的稀疏属性。
- 单线程完整扫描后并发复制。每个引擎实例默认最多 8 个复制线程，同一实例的任务共享额度。允许显式调整，跨进程由调用方协调。
- 不跟随未知 Reparse Point；对 symlink、junction、硬链接、ADS、ACL、只读属性、稀疏文件、长路径等制定显式支持/拒绝策略。未知语义默认不克隆，报告跳过原因，不能静默标记完整成功。
- 尽可能保留需要的时间戳与属性，明确哪些不支持；不应默认继承源 ACL 或其他安全属性而改变目标访问边界。
- 独立操作将文件或目录暂存于目标同级，校验通过后重命名发布，不覆盖同名对象。发布前失败或取消仅清理本次可确认归属的临时对象，发布后保留成果。防护路径穿越、Junction 重定向及源目标嵌套。

本轮采纳整簇克隆、尾部显式读写，精确设置 EOF，按源稀疏语义恢复属性，空文件也要处理。严格模式禁止 IOCTL 失败转复制。整棵树无共享范围时不得返回 Lightweight 成功。检查按句柄得到的真实卷、祖先、文件身份与新建语义是 M1 准入条件，原工具不能用于未知目录。

### 4.3 存储策略

以下模式由 Workspace 解释。Storage 只接收具体复制方式和是否允许读写尾部。对 ReFS 的普通文件，设簇大小为 C、长度为 L。空文件仅新建并处理属性。0 < L < C 直接读写，不做临时稀疏切换。其余按 L − L % C 克隆整簇，余数读写。严格禁止数据复制时，预检发现任一非零余数即拒绝，元数据写入仍存在。未验证的稀疏孔和文件语义不得套用普通文件路径。

按成功处理的数据总量判定实际模式。只要包含共享范围且所有必要项成功，混合小文件和尾部读写仍是 Lightweight。零共享只可按已授权策略报告普通复制或 Standard。权限、未知文件语义、路径冲突及执行中错误不触发自动降级。

每个引擎实例默认最多 8 个复制线程。[72 组热态样本](../experiments/performance.md)支持按不同负载复核表现，不能据此断定所有机器的最优线程数。少量大文件 1、密集小文件读写 4、混合产物 8 仅是性能对照起点。不得直接集成原始 AGY 工具。

| 策略 | 语义 |
|---|---|
| Standard | 仅原生 Git Worktree，不继承缓存 |
| CachedCopy | 普通独立文件复制缓存；明确消耗额外空间 |
| Lightweight | 要求实际块克隆能力；缓存克隆失败必须报告 |
| Auto（可选） | 依用户明确选择的回退策略，选择 Lightweight、CachedCopy 或 Standard |

禁止无提示的物理复制回退，禁止以 NTFS 硬链接或共享可写目录冒充 COW。允许部分缓存目录跳过，但必须在结果中标明工作空间的实际模式和降级原因。显式 Lightweight 严格模式下，必要缓存失败应使创建失败。

### 4.4 统计

扫描是否完整单列。纯克隆、混合、纯读写、空、跳过、失败文件计数互斥。普通文件成功逻辑量等于 clonedBytes + writtenBytes，取消或失败的部分工作单列。克隆字节只表示请求成功范围，不代表独占空间节省。卷差、宿主文件、进程 I/O、物理盘和 NVMe 计数分开，见[写入规范](../experiments/device-writes.md)。

## 5. Git Worktree 与缓存继承策略

### 5.1 Git 语义

使用原生 `git worktree add` 检出指定 Commit 或分支，创建独立 HEAD/Index 与 `.git` 指针。不要复制 `.git`、索引、锁、refs 或原工作目录中的未提交源文件。Git 正常处理 checkout filters、换行符、目标 Commit 的文件集合及相关 Git 行为；子模块、LFS、稀疏检出需要单独明确支持范围。

支持 detached HEAD 与创建新分支两种基本模式。Agent 应有独立任务 ID；Agent 类型仅是元数据。默认拒绝非本工具所有的目标目录、已存在文件以及不可安全检出的分支。提交、合并、PR 不由本项目自动执行。

### 5.2 缓存规则

缓存路径使用显式白名单，相对于工作空间根目录解析。拒绝绝对路径、`..` 逃逸、与目标受 Git 跟踪文件冲突的路径；即使 `.gitignore` 匹配也不代表目录安全。禁止覆盖目标 Git 源码、Git 元数据和已有用户数据。

| 类别 | 默认建议 |
|---|---|
| Rust `target/`、`ext/*/target/`、`native/core/target/` | 仅选择本次命令实测输出根，检查工具与配置 |
| `.nsh/` | 区分工具链和可写缓存；验证版本、路径、构建行为后继承 |
| `node_modules/` | 仅允许可信且依赖图、平台、安装选项和链接语义已验证的子集，变更后重新安装 |
| .NET `bin/`、`obj/` | 默认重建。保留 NuGet 原生共享，目标内 Restore，已观察到旧路径和生成文件残留 |
| Cargo registry/git、NuGet global packages、sccache | 继续使用工具原有全局缓存，不由本项目重新实现 |
| `.git`、构建锁、临时目录、敏感数据 | 禁止或按已验证规则排除；不得自动克隆密钥、凭据、私密配置 |

对于全局 Cargo 替代工具，应识别实际缓存位置，不假设所有产物都在工作目录 `target/`。缓存继承不等于缓存有效：由构建工具指纹判断是否重建；项目仍需支持拒绝不兼容基线、跳过继承及完全冷构建。

本轮 NSH build 只预置公共工具链，冷构建生成约 877 MiB 根 target 和 .nsh 数据，继承后构建 7.01 s。将该路径集作为此版本 build 的候选规则，按实际命令区分扩展独立构建。禁止默认搬运整个历史 37.79 GiB 目录集合。

### 5.3 任务计划

MVP 对 pnpm 项目默认提示使用原生安装，不直接继承带链接的依赖树。[固定夹具对照](../experiments/pnpm-restore.md)显示重复恢复有收益，链接重建和 pnpm 元数据修正留作后续优化，不作为首版验收条件。

先从目标 Git 树识别多个项目，再按显式任务筛选。Profiles 生成含来源、兼容性与排除理由的候选。Workspace 汇入目标 Git 冲突、卷能力、可信版本与租约，形成可预览的 Workspace Inheritance Plan。详见[配置和合并示例](../../design/project-profiles.md)。跨项目依赖必须成组验证，禁止把每个描述文件都当独立缓存根。

## 6. Baseline（缓存基线）

Baseline 是可选的稳定缓存来源，独立于主项目和每个 Agent 的工作目录。仅保存选定任务已验证的缓存及清单，不保存第二份源码或 Git 仓库。递归克隆没有目录级原子性，单次构建锁探测无法保证整个复制期间都没有写入。

```text
已完成构建的工作空间
  -> 明确停止/协调写入
  -> 将获准缓存克隆到同卷临时基线目录
  -> 检查并生成 manifest
  -> 发布不可变 baseline 版本
  -> 创建多个独立可写 Agent Worktree
```

### 6.1 版本与发布

- 基线版本具有唯一 ID、仓库标识、来源 Commit、选定缓存目录、工具链及构建配置摘要、创建时间、执行结果。
- 基线不是 ReFS 原生原子快照；发布过程必须有来源稳定性约束。可先要求用户确保构建已完成，并在受本工具管理的执行流程中持有协调锁；外部构建工具若不配合，不能宣称严格一致快照。
- 已发布版本不得参与构建或原地修改。新的版本在临时目录创建后再发布，旧版本仍可供正在创建的工作空间读取。
- 建立引用/租约协调，防止基线删除与正在进行的克隆竞争。已完成克隆后的文件独立于源目录，不要求保留原基线，但保留基线有助于后续创建。
- **首版更新流程**。首次创建与更新共用显式发布操作。依赖变化时先按任务检查兼容性，不兼容的缓存不继承。开发者在独立工作目录中用原生工具完成依赖恢复、构建和验证，再从可信、停写的目录发布新版本。引擎不主动构建，不自动将 Agent 的修改写回基线。
- 创建工作空间时显式指定兼容版本。新版本发布失败不影响旧版，已建工作空间不自动切换。旧版本仅在无读租约时显式回收。首版不做自动选优、后台刷新或版本合并。

### 6.2 正在构建时的行为

若能可靠识别已知工具的构建锁，则提示、等待有界时间或跳过该缓存，绝不能把瞬态复制失败当作全部成功。`.cargo-lock` 需要验证实际版本及 target/profile 位置；持有本工具的锁仅约束参与本协议的进程。

### 6.3 目录布局与磁盘占用

**已确认 · 按卷集中管理**。同一 ReFS 卷上的多个项目默认共用该卷的管理根，集中存放工作空间、基线和临时目录。用户可以在该卷内自定义管理根。引擎按实际卷身份登记管理根，自动分配工作空间时按项目分组。

主项目由用户自由组织，无需指定统一的 `projects` 目录。主项目与管理根不能相同或互相嵌套，各工作空间也不能重叠。按真实目录身份和祖先关系检查，防止别名绕过。以下目录名仅作示意。

```text
D:\YuG-Workspaces\volume\                ReFS 挂载入口
  Team\Apps\App\                         用户的主项目，含 .git、源码和本地缓存
  .yug\                                  已登记的引擎管理根
    baselines\App\v1\target\             稳定缓存，禁止在这里构建
    workspaces\App\A\                    Git 直接检出源码到此处
      target\                            从 v1 块克隆的可写缓存副本
    workspaces\App\B\                    另一个独立检出
      target\                            同样从 v1 继承，后续独立写入
    staging\                             按操作隔离的临时目录
```

每个 Worktree 只检出一次源码，共用主仓 Git 对象库。只有实际克隆的整簇共享底层数据。改写共享范围时 ReFS 分配独立块。新文件、重新生成的产物、小文件和非对齐尾部要单独计入，构建工具可能重写整个文件。增量编译由构建工具判断，不能用源码改动量推算新增磁盘占用。

容量规划时，按主项目实际占用（含原有缓存）加基线新增占用，再加每个 Worktree 的源码检出、独有数据与元数据。主项目稳定缓存经块克隆发布为基线，再克隆给 Worktree，三者仍共享的块只算一次。更新期间还需为并存版本、临时文件及构建峰值留空间。

宿主视角按卷外文件和 VHDX 实际占用统计，不能再加一遍卷内目录大小。删除副本后，失去最后引用的块可在卷内复用，VHDX 不保证同步缩小。参见[空间与写入测量边界](../experiments/device-writes.md)。

## 7. 工作空间生命周期与恢复

建议逻辑状态：`Creating` → `Cloning` → `Validating` → `Ready`；失败转 `Failed`，删除转 `Removing`，完成后 `Removed`。这些是逻辑状态，并非 OS 级事务。

创建流程：

1. 生成 operation ID 和 workspace ID，写入可恢复的操作记录；预检目标路径、分支、卷能力、空间和缓存规则。
2. 为最终目录执行 `git worktree add`。无需移动已注册的 Worktree 根目录，避免破坏 Git 路径引用。
3. 持有读租约，核对检出后的索引、路径与预览前提。按计划把每个发布单元写入目标卷唯一 staging。严格校验路径、结果及必要元数据。
4. 仅在目标路径不存在且缓存完整时发布目录；目录重命名是单项发布操作，不等于整个工作空间原子创建。
5. 检查 Git 状态及继承结果，持久化 Ready 状态，再返回路径给调用方。失败则保留明确失败状态并按策略清理或重试。

**删除边界（已确认）**

- 移除请求只接受单个 workspace ID。由引擎登记记录定位目标，核对仓库、Git Worktree 登记、受管父目录、实际卷和工作目录 ID。仅凭同卷、路径前缀、目录名或目录内的标记文件均不能授权删除。
- 锁定目标工作空间并在操作期间保护路径身份。只移除该 Worktree 及其对应 Git 登记，不删除主项目、管理根、基线、相邻空间或其他操作的临时目录。不得沿链接进入其他目录。工作空间内若发现另一个登记的工作空间，立即停止。
- 同名目录被重建、目标被调换、登记冲突或无法持续保证身份时，停止并报告残留。强制选项也不能绕过归属、边界和身份检查。Git 移除失败后不改用按路径递归删除。恢复时若尚未完成 Git 登记，只能按创建记录核验并清理本次操作拥有的对象。

M1 允许进程强杀后留下临时对象，不扫描历史残留或断点续传。以下恢复设计由 M3 用于受管工作空间，首版仅显式恢复，不做无人值守清理。

- 使用操作记录绑定 staging、Worktree、分支及所有权；记录必须在产生副作用之前写入，并验证异常退出后的可读性。具体采用 SQLite 还是原子文件记录待定。
- 使用跨进程锁与 operation ID，区分正在运行与已失效的操作；不能仅根据目录名称或进程 PID 判断可删除。
- 对进程中断、卷卸载、磁盘满、文件占用和访问拒绝，提供可重试或显式失败状态；按实际错误码分类。
- 恢复只允许清理能够确认由当前工具创建且没有用户工作成果的残留目录。对 Ready 工作空间、未知目录、非工具创建分支及未提交文件，默认保留，删除前需要明确授权。
- 正常删除使用原生 `git worktree remove`；强制删除需要独立显式选项，不能默认 `--force`。`git worktree prune` 可能影响仓库中其他工作空间，须限制使用并在实验中验证。
- 移除前检查运行中的任务和未保存的成果，包括未跟踪文件及被忽略目录中的用户文件。成功移除整个 Worktree 时一并移除其目录内的缓存副本，不遍历删除基线、其他工作空间或外部共享缓存。移除失败要报告残留。验收时应核对剩余工作空间和基线的内容，并验证剩余副本仍能独立构建。
- 提供 inspect/recover 与 dry-run，使 CLI 和 GUI 能展示真实状态、故障原因及安全的下一步。

## 8. CLI 与集成草案

**已确认**。命令名为 `yugfs`。M1 提供六个操作，克隆预览与执行共用参数，预览增加 `--dry-run`。以下为设计示例，尚未实现。

```powershell
yugfs doctor
yugfs volume create D:\YuG-Workspaces --size 100GB
yugfs volume list
yugfs volume info <volume-id>
yugfs volume mount <volume-id>
yugfs clone R:\Base R:\Clone --dry-run --json
yugfs clone R:\Base R:\Clone --json
```

### 8.1 工作空间创建

**已确认**。在当前仓库可识别、管理根可确定且满足部署条件时，支持直接执行 `yugfs workspace create`。引擎自动生成名称、分配不冲突的目标目录，并向调用方返回实际路径。CLI 和 Rust Library 使用相同的分配规则。

调用方也可以指定完整目标路径。显式指定时只使用该位置，路径冲突时报告原因，不覆盖或自动换到其他位置。两种方式都须满足同一 ReFS 卷、目录隔离和身份核验要求。

自动分配沿用[按卷集中管理的约定](#63-目录布局与磁盘占用)。单次指定目标路径不改变该卷的管理根。

**已确认 · 首次自动初始化，保留显式初始化**。首次执行 `yugfs workspace create` 时，若该卷尚未登记管理根，引擎在部署和路径检查通过后自动初始化。受管卷默认使用已核验的卷入口下的 `.yug`，已有 ReFS 卷默认使用卷根下的 `.yug`。已有登记时沿用登记位置。用户也可提前执行 `yugfs init`，或用 `yugfs init --root <目录>` 指定同卷管理根。

初始化只建立管理目录和登记信息，不创建镜像、格式化磁盘或迁移项目。默认位置无权限或已被不属于引擎的目录占用时停止，提示指定其他位置。已登记入口失效时不得回退到宿主目录。`--dry-run` 只展示预计位置和操作，不创建目录或写入登记。

**已确认 · M2 创建规则**。工作空间 ID 独立且不可变，自动目录名为 `ws-短ID`，指定名称时为 `名称-短ID`。显示名称可重复。按主仓名称和本地 Git 公共目录身份短 ID 分组，同一仓库的不同 Worktree 属于同一项目，同名独立仓库互不混用。显式目标可在管理根外，仍须在同卷安全范围内并统一登记。重复初始化同一管理根返回已有信息，指定其他根时拒绝，M2 不迁移。

默认从当前 HEAD 的确定提交创建 detached HEAD。用 `--repo` 指定仓库，`--from` 指定本地可解析的版本，`--branch` 检出未被占用的已有本地分支，`--new-branch` 创建新分支。分支已占用或版本冲突时拒绝。主项目有未提交修改时允许创建，明确提示未带入的修改。默认不抓取远程引用，不复制暂存区或未跟踪源码。

默认 Standard。按[任务与继承规则](../../design/project-profiles.md)自动检测、显式选择，允许从明确授权、已停写的可信来源直接继承。返回源码、缓存、准备状态和建议动作，默认不安装、还原或构建。正式不可变基线、租约及恢复属于 M3。

```powershell
yugfs init --root R:\AgentSpaces
yugfs workspace create
yugfs workspace create --repo R:\Projects\App --from dev --new-branch feature/login --name login --dry-run --json
```

### 8.2 后续命令草案

以下具体参数另议。

```powershell

# 预览指定任务，不执行安装或构建
yugfs workspace create --from HEAD --task web --task api --baseline <id> --dry-run --json

# 首次创建和后续更新均从已验证、已停写的来源发布新版本
yugfs baseline create --repo R:\Projects\YuG-Git --inherit target --inherit .nsh --json

# 创建独立任务工作空间
yugfs workspace create --repo R:\Projects\YuG-Git --new-branch agent/task-001 --from HEAD --path R:\.yug\workspaces\task-001 --baseline <id> --mode lightweight --json

# 查看状态与故障恢复预览
yugfs workspace list --json
yugfs workspace info <workspace-id> --json
yugfs workspace recover --dry-run --json

# 正常删除（默认保护未提交成果）
yugfs workspace remove <workspace-id> --json
```

CLI 默认展示文本和进度。指定 `--json` 时 stdout 只输出一个最终 JSON 对象，进度与诊断写入 stderr。成功、失败、取消共用版本化外层结构。部分统计和清理失败详情单独保留，不覆盖原始错误。调用方使用退出码和稳定错误码判断结果。Rust Library 支持进度回调，首版不提供 JSONL 事件流。详见[输出与错误契约](../../design/storage-engine.md#91-输出与错误契约已确认)。

YuG-Git：优先调用 Rust Library 或版本化 CLI（根据现有后端集成复杂度选择），负责展示状态及用户交互，不复制底层代码。YuG-Loop/T3/其他 Agent 可通过 CLI 获得 Ready 工作目录。是否支持 T3 原生集成点需要另外调查，不能假设已具备相关接口。

## 9. M0 实验计划与验收进度

新增 P0/P1/P2 见[跨技术栈验证计划](m0-validation-plan.md)。本版 A/B/C/D 分别为原树重复、标准、显式复制、ReFS；第 9.1 节历史 A–F 保留原含义，禁止按字母跨表合并。

以下保留 M0 原计划供追踪，不是新一轮开发任务。9.1 主对照及 core 六组已完成，9.2 原实现未通过，受控探针通过限定样本。9.3 合作式租约及六阶段强杀通过，后续[原生卷补测](../experiments/native-volume.md)完成受控卸载和重挂，未实测断电。9.4 已完成同卷热态 72 次与 NSH 三组，未清空系统缓存。9.5 已验证最小库、CLI、取消和恢复。[历史决策记录](../experiments/decision-log.md)保留实验时的提案，M1 接口以[当前设计](../../design/storage-engine.md)为准。

目标是细化已有 PoC、审查实现质量、控制实验变量，并将结果转化为正式接口与测试规范。先检查现有实验资产，不从零重做。未经用户授权不得改动原始仓库、格式化磁盘、创建额外大容量 VHDX、修改全局环境或卸载工具。

### 9.1 P0：证据审计与第三方缓存控制

读取原始 PoC Rust 源码、PowerShell 脚本和 JSON，核对报告的计时、单位、采样、退出码、空间变化、文件校验和实际构建命令。现有路径见附录。对不一致的结果保留原始值及解释，不直接修饰数据。

采集 `Get-Command cargo -All`、`rustup which cargo`、`RUSTC_WRAPPER`、`RUSTC_WORKSPACE_WRAPPER`、`CARGO_TARGET_DIR`、`CARGO_BUILD_BUILD_DIR`、`CARGO_HOME`、相关 `CARGO_BUILD_*` 环境变量、各级 `.cargo/config` / `.cargo/config.toml`、`sccache --show-stats`。确认 NSH 启动的 Cargo、rustc 与 wrapper 的实际路径及缓存写入位置。使用进程级独立环境覆盖配置，保留用户原有工具及全局缓存。

| 组别 | Cargo | sccache | Worktree |
|---|---|---|---|
| A | 官方 | 禁用 | Standard |
| B | 官方 | 禁用 | Lightweight |
| C | huacnlee/cargo | 禁用 | Standard |
| D | huacnlee/cargo | 禁用 | Lightweight |
| E | 官方 | 启用 | Standard |
| F | 官方 | 启用 | Lightweight |

- 固定 Commit、编译器实际版本、构建参数、依赖与构建目标。A/B 为必须完成的主要因果对照；C–F 如果工具组合不兼容，报告原因而不强行执行。
- 对比普通复制继承缓存组，隔离文件系统克隆收益与缓存继承收益。
- 统一可用的依赖下载缓存；冷构建指无编译产物缓存，不应混入网络下载时间。第三方工具分别使用隔离的冷、热缓存目录；不能安全隔离时注明限制，不删除现有全局缓存。
- 逐组检查编译指纹、实际重编 crate、sccache 前后统计与所有相关卷的空间变化。单独计入基线准备成本，明确创建耗时与构建耗时。
- 对 NSH 至少验证实际 `node scripts/nsh.mjs build` 的工具调用链及缓存状态；完整 package 测试另行安排。

验收：能够分别解释 ReFS 物理共享、普通缓存继承、huacnlee/cargo、sccache 各自的贡献；不能排除干扰时，明确该数据不能用于独立收益结论。

### 9.2 P0：块克隆实现审查与文件语义

审查已有约 300 行 Rust PoC（以实际源码为准），尤其是 FFI 结构布局、句柄释放、错误码、整数溢出、范围对齐、EOF、并发及路径安全。查阅微软官方 API 文档核实所有前置条件，不将特定 ReFS 版本行为直接视为通用保证。

测试 0/1/4095/4096/4097 字节、非对齐大文件、原本稀疏的文件、超大文件分块、不同完整性设置（可用时）、只读文件、ACL、ADS、硬链接、符号链接、Junction、长路径、Unicode 路径、源目标相同/嵌套、跨卷、目标已存在、源文件同时改写或删除。验证文件大小、哈希、所需属性、失败统计及清理。对于未支持的类型必须明确拒绝或报告跳过。

验收：严格模式下无静默回退、无误报成功、无覆盖现有文件、无路径逃逸，错误路径源文件不受损。建立最小可重复的自动化测试集。

### 9.3 P0：一致性、基线与故障恢复

- 验证 Cargo 正在构建时的实际锁范围、锁持有期间外部克隆的行为；构造“检测后立刻启动构建”的竞争，证明仅探测锁不足以保证快照一致。
- 构造已完成构建的稳定基线，并行创建多个 Worktree；验证基线在读取期间不会被更新或删除。
- 设计最小的 operation journal、跨进程锁、staging 发布及恢复原型；在各阶段强杀进程，测试重复恢复、同时创建、同名任务、磁盘满、卷卸载、权限不足。
- 特别验证含用户修改的 Worktree 不会被恢复流程强删；验证外部 Git Worktree 和分支不被误删除。

验收：未 Ready 的工作空间不会被返回为成功；重启后状态可识别、可重试或安全清理；失败恢复不损伤源、其他工作空间或用户文件。

### 9.4 P1：严格性能对照与可扩展性

- 同一 ReFS 卷内比较显式普通物理复制与 Win32 块克隆；不要将 D:→R: 的跨卷复制作为唯一对照。在 23H2 上不能使用 `/NOCLONE` 时，选择明确不调用克隆 API 的读写复制程序，并验证物理空间变化。
- 使用大文件、数万小文件及真实构建目录，测试 1/4/8/16 线程；区分冷、热元数据缓存。至少三次重复，报告中位数与范围，记录 CPU、内存、磁盘 I/O。
- 对完整 NSH `build` 验证冷 Standard、普通复制继承、Lightweight；资源允许才测试完整 package、多工作空间并行。不要用三份单独测量值冒充三并发实测。
- 分阶段观察 ReFS 卷内可用空间及宿主 VHDX 大小。适度增加循环次数但设定容量预算；若安全阈值不足则停止。
- 验证真实 Git 分支、dirty base、submodule/LFS/checkout filter（可构造小仓库）、跨分支缓存路径冲突与 Git 状态。

验收：给出可重现且公平的性能比较；明确磁盘指标的测量误差、缓存预热、宿主空间和并行资源限制。现阶段不要求达到固定速度倍数。

### 9.5 P1：产品化接口验证

基于前述结果细化 Storage、Baseline、Workspace、Git Adapter 的数据结构和错误模型。确定 CLI 的 JSON schema、退出码、回退策略与默认行为。验证最小 Rust Library 和 CLI 的调用方式、取消与恢复，不提前开发 GUI。

### 9.6 实验执行约束与交付

- 优先复用现有 R: 实验卷；先确认宿主和卷内剩余容量。已有 VHDX 报告体积约 87.19 GB（100 GB 虚拟卷），不能仅依据 R: 剩余空间判断安全。
- 以用户授权的实验目录为边界，默认不改动原始 YuG-Git。若需要管理员权限、额外软件、全盘操作或显著增加存储消耗，说明并获得确认。
- 先保存实验前后环境快照，使用相同命令及明确配置。失败、未测、推算和实测分别标注。
- 保留原始数据、脚本、日志及最小复现代码；不要仅输出结论。避免在日志中泄露用户凭据、环境变量中的密钥。
- 建议先完成 P0，再根据结果执行 P1；若已有证据足够，则不必机械重复所有项目。

建议输出：

```text
docs/
  design.md                       # 更新后的总体设计
  experiments/
    cache-control.md              # 第三方缓存实验
    clone-correctness.md          # 文件语义与 API 审查
    consistency-recovery.md       # 一致性与恢复实验
    performance.md                # 严格性能对照
    decision-log.md               # 技术决策及依据
benchmarks/
  scripts/                        # 可重复执行的实验脚本
  results/                        # 原始 JSON/CSV/日志（按 run ID）
```

每份实验报告包含：环境与变量、假设、操作步骤、实际命令、原始数据路径、结果、限制、未覆盖项、是否通过及对设计的影响。

## 10. MVP 实现顺序与验收

| 里程碑 | 内容 | 验收条件 |
|---|---|---|
| M0 实验细化 | 源码审查、受控缓存对照、关键故障测试 | 形成证据与技术决策；未知项明确 |
| M1 Storage | doctor、独立目录克隆、严格报告 | 同卷 COW、独立写删、无静默回退、边界测试通过 |
| M1 Volume | 创建、查看、挂载，默认使用目录入口 | 无盘符克隆和重新挂载通过，错误挂载不写宿主，既有卷不被修改配置 |
| M2 Workspace + Profiles | 原生 Git、显式任务、有限检测、计划预览 | Rust、Node.js、.NET 及混合项目的决策可解释。依赖变更、冲突、旧路径及链接反例通过 |
| M3 Baseline/Recovery | 稳定基线发布、生命周期记录、恢复 | 并发与异常中断可安全识别；不误删用户数据 |
| M4 集成 | CLI JSON 契约、Library 接口、YuG-Git 接入示例 | 可独立使用；上层无需了解 Win32；兼容明确降级 |

MVP 优先支持 Windows ReFS；Linux/macOS 只保留后端扩展边界。批量大小、缓冲区容量、空间预检阈值（报告曾建议 1 GB，但仅是初始建议）、基线淘汰策略和持久化介质仍需结合实验及实现成本确定。

## 11. 风险与开放决策

| 风险/决策 | 处理原则 |
|---|---|
| 主项目仍在 NTFS | 提示在目标 ReFS 卷上准备主项目，不自动迁移或修改原目录 |
| 主项目、基线或工作空间跨卷 | 即使两卷都是 ReFS 也在创建前拒绝，不自动改用普通复制 |
| 动态 VHDX 体积不随内部删除缩小 | 分别监测宿主及卷内容量；推荐具备条件时使用物理 Dev Drive；压缩由用户明确执行 |
| 缓存文件并发修改 | 稳定来源、基线发布、协调锁；拒绝把目录复制称为原子快照 |
| 缓存投毒或敏感信息 | 只继承明确可信的项目路径；不自动共享来自不可信 Agent 的缓存，不继承凭据 |
| 文件语义差异 | 建立支持矩阵与拒绝策略，避免跳过关键文件却声称完成 |
| Git 元数据仍共享 | 保留 Git 原生语义；工作空间非安全沙箱 |
| 构建路径变化与缓存失效 | 由各构建工具验证；不承诺任意项目都可增量构建 |
| 实际磁盘占用统计 | 标注逻辑大小、卷空间增量、VHDX 宿主增量的区别 |
| 基线一致性与持久化 | 已验证合作式租约和文件日志原型，真实卷故障与断电耐久性待测 |
| 正式包名、许可证、集成细节 | 尚未最终确定，M1 已确定 Core 与 CLI 两个 crate |

## 12. 阶段结论

允许启动 M1 的受限实现，不代表已达到对外发布条件。后续先补足安全边界和混合计数，按任务验收 Profiles。暂缓无人值守清理与上层默认开启。已有数据不支持对所有技术栈承诺加速。

## 附录 A：已有报告与实验资产

同目录输入报告：

1. [初始 PoC](../../../benchmarks/legacy-refs-poc/results/windows-refs-lightweight-worktree-poc-report.md)。
2. [六项补充实验](../../../benchmarks/legacy-refs-poc/results/windows-refs-lightweight-worktree-supplement-report.md)。

已核实以下本机资产。补充实验数据同样位于 R:\refs-poc\results。

- `R:\refs-poc\tools\refs-clone\src\main.rs`
- `R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe`
- `R:\refs-poc\scripts\phase2-block-clone.ps1`、`phase3-cow-isolation.ps1`、`phase4-git-worktree.ps1`、`phase5-official-cargo.ps1`、`phase6-agent-sim.ps1`
- `R:\refs-poc\results\phase2.json`、`phase3.json`、`phase4.json`、`phase5.json`、`phase5-official-cargo.json`、`phase6.json`
- 补充实验原始文件：`suppl1-nsh-full-build.json`、`suppl2-concurrent-build.json`、`suppl3-invalidation.json`、`suppl4-fault-recovery.json`、`suppl5-full-38gb-clone.json`、`suppl6-long-term-churn.json`（具体目录由 Codex 检索确认）。

## 附录 B：官方技术参考

- Microsoft Dev Drive：https://learn.microsoft.com/en-us/windows/dev-drive/
- ReFS Block Cloning：https://learn.microsoft.com/en-us/windows-server/storage/refs/block-cloning
- Win32 Block Cloning：https://learn.microsoft.com/en-us/windows/win32/fileio/block-cloning
- FSCTL_DUPLICATE_EXTENTS_TO_FILE：https://learn.microsoft.com/en-us/windows/win32/api/winioctl/ni-winioctl-fsctl_duplicate_extents_to_file
- Git Worktree：https://git-scm.com/docs/git-worktree
- Cargo Configuration：https://doc.rust-lang.org/cargo/reference/config.html
- huacnlee/cargo：https://huacnlee.github.io/cargo/
- sccache：https://github.com/mozilla/sccache
