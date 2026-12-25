# YuG-Agents-FS 产品需求文档

> 文档定位：描述 `YuG-Agents-FS` 作为**通用轻量化工作空间引擎**的产品定位、核心架构原则、功能需求、安全约束与验收标准。  
> 配套文档：[功能清单](features.md) · [总体系统架构](design/architecture.md) · [待开发与路线图](roadmap.md)

---

## 1. 产品定位

YuGFS（`YuG-Agents-FS`）是一个基于 Windows ReFS Copy-on-Write（Block Cloning）能力的**通用轻量化工作空间引擎**，主要解决本地多 Agent、多工作空间并行开发时产生的重复物理存储问题。

核心目标：
1. 快速派生独立可写的工作空间（同时支持 Git 仓库与普通非 Git 目录）。
2. 降低多个工作空间的实际物理磁盘占用。
3. 保证文件修改、覆盖、删除相互独立。
4. 与现有开发工具透明共存（官方 Cargo、`huacnlee/cargo`、`sccache`、NSH、.NET、npm/pnpm 及未知技术栈）。
5. 支持工作空间快照（Snapshot）、恢复与再次派生。
6. 提供真实、可解释的存储收益统计（默认轻量统计 + `--deep` 物理簇测量）。
7. 尽可能降低自身引入的额外性能开销。

> 构建加速属于附加收益，不作为核心目标。对于已有高效全局缓存的工具（如 `huacnlee/cargo`、`sccache`、NuGet、pnpm），YuGFS 没有明显额外空间收益属于正常情况；**没有收益可以接受，但不能明显拖累原有开发流程，更不能破坏外部工具的正常行为。**

---

## 2. 核心架构原则

### 2.1 技术栈无关
- Storage Engine 不依赖 Git、编程语言、构建工具、包管理器或 Agent。
- 通用 Workspace Engine 不强制依赖 Project Profiles、BuildFacts、构建任务、`.yug-workspace.toml` 或预先创建的 Baseline。
- 不根据项目语言或是否存在全局缓存决定是否启用 COW。

### 2.2 外部工具透明
YuGFS 严禁修改外部工具的命令、环境变量、配置文件、全局缓存目录或构建产物内容，不拦截运行期文件读写，不要求自身常驻运行。工作空间创建完成后，与普通 Windows 目录具有完全一致的使用方式。

### 2.3 存储正确性
- 使用真实 ReFS Block Cloning（`FSCTL_DUPLICATE_EXTENTS_TO_FILE`）实现物理块共享。
- 不使用跨工作空间可写硬链接模拟 COW；不跟随未知外部 Junction/Symlink 递归克隆。
- 不破坏 Git HEAD、Index、Branch 与 Worktree 正确性。
- 不将文件级 Block Cloning 宣称为 OS 级原子目录快照；不将 `clonedBytes` 直接等同于净物理节省 `savedBytes`；不静默执行大规模普通物理复制。

### 2.4 性能原则
- 进程内批量执行，避免每文件启动子进程与重复能力探测。
- 避免对无法共享整簇的小文件执行无意义的块克隆 IOCTL。
- 默认轻量统计不显著增加创建耗时；不通过削弱安全检查换取性能。

---

## 3. 功能性需求（FR）

### FR-1：通用 Storage Engine
- 文件级 COW 决策：同卷满足条件的大文件优先 COW + 尾部读写；小文件高效复制；稀疏文件保留稀疏空洞语义；树内闭合硬链接支持 `PreserveInternal`（源目标写隔离且目标内重建硬链接）与 `SplitInternal`；外部硬链接与未知重解析点明确拒绝。
- 进程内批量计划与执行（`plan_batch` / `execute_batch`），复用卷探测与线程池预算，支持取消与暂存原子发布。

### FR-2：通用 Workspace Engine 与 Git 集成
- 默认 `lightweight` 通用派生，无需项目配置或 Baseline；`standard` 作为显式兼容选项。
- 明确区分三种互斥来源：
  - `--ref <rev>`（默认 `HEAD`）：跟踪源码一律交由原生 Git 检出，以保证 CRLF/LF、`.gitattributes`、filter、LFS、submodule、sparse-checkout、大小写与 index 标志语义正确；未继承额外文件时如实报告 `actualMode: "standard"` 与 `cloneVerified: null`。
  - `--current`：在协作式来源 Lease 与递归元数据稳定性指纹复核、无冲突 Index 的前提下，派生当前工作树修改、删除及允许继承的未跟踪/ignored 文件（计划与递归执行阶段统一过滤敏感文件与临时锁文件）。
  - `--snapshot <target>`：在共享读锁与完整性校验（含发布前暂存树 SHA-256 复核）下从不可变 Snapshot 派生。
- 保留外部 Git Worktree（如 T3 Code）安全应用非跟踪状态的入口（`workspace apply`），默认采用 `SkipExisting` 冲突策略并同时检查目标 HEAD、Index、已有磁盘文件/目录及祖先路径，绝不覆盖外部 Worktree 已有用户文件或跟踪源码。
- 完整复用现有生命周期管理（`list`、`info`、`remove`、`recover`、`lease`、`prune-git`），并支持普通非 Git 目录工作空间。

### FR-3：Snapshot Engine 与共享不可变基础设施
- 从 Baseline 抽取共享不可变基础设施（锁、原子记录 I/O、内容完整性校验、异常恢复），消除重复实现。
- 支持 `snapshot create/list/info(--verify)/restore/remove/prune/recover` 与版本化 `SnapshotManifest`（v1）。
- 对 Git 工作空间 Snapshot 在主仓维护受管隐藏引用 `refs/yugfs/snapshots/<id>` 保活 Git 对象；区分并准确恢复文件原始只读属性与 Snapshot 保护只读属性。
- 保持历史 Baseline 数据可读与命令兼容，不丢失已有用户数据。

### FR-4：统一 Statistics
- 默认轻量统计（`OperationStats`）：记录文件分类计数、逻辑/克隆/写入/空洞字节、各阶段耗时及跳过/回退原因。
- 可选深度物理簇分析（`stats --deep` / `workspace stats <target> --deep`）：基于 `FSCTL_GET_RETRIEVAL_POINTERS` 只读探针，按文件 ID 去重硬链接，显式区分 `LCN < 0`（稀疏/未落盘），严格分离逻辑大小、`clonedBytes` 与真实共享/独占物理簇。

### FR-5：Volume Manager 与 VHDX 空间管理
- 保留 Windows 原生动态 VHDX 创建、挂载、开机自动挂载、Operation Journal 与保守 `volume recover`。
- 区分虚拟容量、镜像长度、宿主实际分配、ReFS 卷内占用、`imageSparse` 与物理 Dev Drive。
- 提供纯只读安全 Compact 预检（`volume compact-preflight`），未经显式授权严禁卸载或压缩用户正在使用的 VHDX。

### FR-6：CLI、Rust Library 与 Agent Skill
- 统一 CLI 契约，全部命令支持 `--json`（`schemaVersion: 1`，Draft 2020-12 Schema 回归）与稳定退出码（`0/1/2/3/4/5/130`）。
- 同步更新面向 Coding Agent 的 `skills/yugfs/SKILL.md`，体现通用轻量化工作空间新定位。

---

## 4. 非功能性需求与安全约束

- **句柄锚定与身份校验**：按真实卷 GUID、卷序列号与文件/目录 ID 核验所有源、目标、挂载入口、工作空间与 Snapshot 归属。
- **敏感路径与防越界硬红线**：内置跳过/拒绝 `.git`、`.env*`、`*.pem`/`*.key`/`*.pfx`/`*.p12`/`id_*` 等敏感文件；禁止目录嵌套、路径穿越与外部重解析点跟随。
- **协作锁与非原子边界诚实声明**：明确协作锁无法阻止未接入协议的外部进程，文件级 COW 不提供 OS 级原子目录快照。
- **零外部磁盘脚本与无常驻服务**：核心运行时纯 Rust 调用 Win32/WMI 与 Git，不引入后台常驻服务或文件系统过滤驱动。

---

## 5. 明确非目标

GUI、自定义文件系统驱动、常驻文件监控或后台去重服务、自研编译缓存系统、分布式/云端缓存、远程构建、Agent 调度器、进程权限沙箱、大量构建工具专用适配器、Linux/macOS 存储后端正式实现。
