# 总体系统架构设计

> 配套详细设计：[存储引擎](storage-engine.md) · [受管工作卷](volume-manager.md) · [工作空间生命周期与安全删除](workspace-lifecycle.md) · [Project Profiles 与跨提交复用](project-profiles.md) · [存储能力解耦（NTFS / ReFS）](storage-capability-decoupling.md)  
> 对外契约与运维：[CLI JSON Schema v1](../../schemas/README.md) · [功能清单](../features.md) · [日常运维与恢复手册](../guides/operations.md)  
> 历史基线归档：[M0 设计与验证基线](../archive/milestones/m0-design-and-validation-baseline.md)

---

## 1. 架构原则与分层

`YuG-Agents-FS` 采用严格的职责分层：策略规划与文件执行分离、业务语义与平台系统调用分离、CLI 表现层与核心库单向依赖、测试故障注入与正式发布构建在编译期物理隔离。

```mermaid
flowchart TD
    A["开发者 / Coding Agent / 上层工具 (YuG-Git, YuG-Loop)"] --> B["CLI (yugfs) / Rust Library (yugfs-core)"]
    B --> W["Workspace Manager"]
    B --> V["Volume Manager"]
    B --> S["Storage Engine"]
    W --> V
    W --> G["Git Adapter"]
    W --> P["Project Profiles & BuildFacts"]
    W --> L["Baseline Manager & Apply"]
    W --> R["Lifecycle, Lease & Recovery"]
    W --> S
    L --> S
    V --> S
    S --> F["Windows ReFS Backend"]
    S --> C["Standard Copy Backend"]
    S -. "未来扩展" .-> X["Linux Reflink / macOS APFS"]
```

### 模块职责与边界

| 模块 | 职责 | 禁止事项 |
|---|---|---|
| **CLI (`crates/cli`)** | 参数解析、控制台信号处理（`Ctrl+C` / `Ctrl+Break`）、文本/JSON 输出、进度分流与退出码映射 | 不复制核心策略，不直接操作磁盘或文件系统状态 |
| **Workspace Manager** | 协调 Git、Profiles、Baseline 与 Storage；冻结继承计划、执行容量预检、管理跨权限协调锁与生命周期状态 | 不在编排层硬编码构建工具细节或 Win32 调用 |
| **Git Adapter** | 解析目标 OID、无外部过滤器只读预检（`status --porcelain=v1 -z`）、Detached HEAD 持久引用可达性检查、原生 `git worktree add/remove/list` 与显式 `prune` | 不解释构建缓存语义，不复制 `.git` 内部文件，不在普通删除中静默执行全局 `git worktree prune` |
| **Project Profiles** | 无副作用发现多项目与任务、合并 `.yug-workspace.toml`、采集带来源可信度（`FactProvenance`）的 `BuildFacts`、执行技术栈策略校验及 pnpm 联接/路径修正 | 不执行仓库脚本，不采集凭据或环境变量全集，不将推断建议冒充已验证事实 |
| **Baseline Manager & Apply** | 发布不可变缓存基线、施加只读属性与流式 SHA-256 内容完整性清单、维护共享读锁、支持向外部同卷 Worktree 应用基线（`baseline apply`）与淘汰/恢复 | 不允许在基线目录原地构建，不静默消费被篡改的基线，不自动回写 Agent 修改 |
| **Lifecycle, Lease & Recovery** | 持久化工作空间记录、状态/使用态巡检、协作式 `WorkspaceLease`、安全删除（区分正常安全删除与 `--force`）、异常恢复与独立 `workspace prune-git` | 不以路径前缀或目录名作为删除授权，不静默清理用户成果或未知忽略文件 |
| **Volume Manager** | 通过 Win32 + WMI 原生创建动态 VHDX、维护建卷 Operation Journal 与宿主互斥锁、初始化 GPT、格式化 ReFS、目录挂载、开机自动挂载（Task Scheduler COM）、`volume recover` 与双侧容量评估 | 不调用外部磁盘脚本，不接管用户已有分区，恢复流程不自动删除 VHDX 或格式化/强卸卷 |
| **Storage Engine** | 真实卷能力探测、单线程扫描、实例级多线程块克隆/复制、稀疏文件、树内闭环硬链接 CoW 拆分、句柄锚定安全校验、流式 SHA-256 树哈希、只读属性保护与暂存发布 | 不感知 Git、语言、项目或 Agent |

---

## 2. 仓库代码布局

产品 Cargo Workspace 仅包含 `crates/core`（`yugfs-core`）和 `crates/cli`（`yugfs`），与 `benchmarks/` 实验资产解耦；对外机器契约与持续验证沉淀在 `schemas/` 与 `.github/workflows/ci.yml`：

```text
yug-agents-fs/
  Cargo.toml
  .github/
    workflows/
      ci.yml                        # Windows 分层 CI：fmt/check/clippy、NTFS Tier 1、故障注入套件、Tier 2 审计清单、Release 构建
  schemas/
    README.md                       # CLI JSON Schema v1 版本演进规则、顶层信封与退出码规范
    yugfs-cli-v1.schema.json        # Draft 2020-12 正式 CLI JSON Schema（覆盖 23 项子命令）
  crates/
    core/
      src/
        lib.rs                      # 公开入口、统一 Error/退出码映射、编译期隔离的 maybe_fail 注入点
        fault.rs                    # 统一测试故障注入框架（仅 #[cfg(any(test, feature = "fault-injection"))] 编译）
        storage/
          mod.rs                    # Engine、Request、Plan、CloneMode、Capabilities、Counts 统计契约
          execute.rs                # 并发调度、暂存发布、取消清理、稀疏区间与树内硬链接 CoW 拆分
          platform.rs               # Win32 句柄锚定、块克隆 IOCTL、流式 SHA-256 树哈希、只读属性保护与特殊文件检查
        volume/
          mod.rs                    # 受管卷登记、list/info/create/mount 与安全重挂编排
          native.rs                 # Win32 虚拟磁盘（VHD）与挂载点绑定
          provider.rs               # Windows Storage WMI (MSFT_Disk/Volume) 封装
          ops.rs                    # 卷操作抽象（VolumeOps / RealVolumeOps）便于无破坏测试与恢复核验
          journal.rs                # Volume Operation Journal 状态机持久化与宿主互斥锁（HostCreateLock）
          capacity.rs               # ReFS 卷内空间 + 宿主 NTFS 空间 + VHDX 膨胀评估与写入预检
          recovery.rs               # volume recover 实时身份核验、异常诊断与保守幂等补齐登记
          automount.rs              # 基于 Task Scheduler 2.0 COM 的开机自动挂载任务管理
        workspace/
          mod.rs                    # Workspace 创建规划、init、容量预检与总编排
          git.rs                    # 原生 Git Worktree、无外部过滤器状态预检与持久引用可达性检查
          apply.rs                  # baseline apply：向外部同卷 Worktree 应用受管 Baseline（含兼容策略评估）
          lifecycle/
            mod.rs                  # 生命周期模块入口与公开 API 重导出
            record.rs               # WorkspaceRecord / RecordState 原子持久化、作用域解析与嵌套工作空间防护
            lock.rs                 # 跨权限 WorkspaceLock、Cargo 构建锁探测与引擎临时名严格匹配
            lease.rs                # 轻量级协作式 WorkspaceLease（句柄锁型与外部 PID/显式释放型）
            inspect.rs              # 只读巡检、WorkspaceStatus / UsageState / HeadPreservation 与文件分类
            remove.rs               # 安全删除模型（正常安全删除 vs --force）与受管缓存精准清理
            recovery.rs             # 中断/失败工作空间恢复与孤立 .yugfs-* 临时残留清理
            prune_git.rs            # 显式授权的仓库级 workspace prune-git（--dry-run / --yes）
            tests.rs                # 生命周期安全边界单元测试
          baseline/
            mod.rs                  # Baseline 模块入口、不可变边界常量与公共类型
            record.rs               # BaselineRecord / BaselineEntry 持久化与路径校验
            lock.rs                 # Baseline 共享读锁 / 排他写锁（BaselineLock）
            integrity.rs            # 流式 SHA-256 树内容完整性校验与 BASELINE_TAMPERED 检出
            create.rs               # Baseline 捕获、只读属性保护、树签名锚定与发布
            inspect.rs              # Baseline 列表、详情与完整性状态巡检
            resolve.rs              # Workspace 创建与 Apply 阶段的 Baseline 解析与同提交/兼容选择
            remove.rs               # Baseline 显式删除与按保留策略裁剪（prune）
            recovery.rs             # 未完成/异常 Baseline 恢复清理
            tests.rs                # Baseline 完整性、只读保护与恢复单元测试
          profiles.rs               # 多项目发现、.yug-workspace.toml 全量解析、排除规则与任务规划
          profiles/
            build_facts.rs          # FactProvenance、BuildFacts 采集、兼容性评估与跨提交 ReuseTier 策略
            pnpm.rs                 # 受控 pnpm 内部 Junction 重建与元数据路径修正
      tests/                        # 集成测试：storage、security、volume_recovery、fault_injection、refs(Tier 2)
    cli/
      src/
        main.rs                     # 入口、doctor/clone/volume 调度、统一 JSON 包装与退出码
        workspace_cli.rs            # init 与 workspace（含 recover / prune-git / lease）子命令
        baseline_cli.rs             # baseline（含 apply / prune / recover）子命令
      tests/
        contract.rs                 # 加载 schemas/yugfs-cli-v1.schema.json 的纯 Rust Draft 2020-12 契约回归测试
        workspace.rs                # CLI 工作空间端到端测试
  benchmarks/                       # 实验脚本、夹具与历史原始批次（非运行时依赖）
  docs/                             # 分类文档中心
```

---

## 3. 核心机制设计

### 3.1 同卷集中管理布局与主机登记目录

同一支持块克隆的 ReFS 卷（无论是物理 Dev Drive 还是受管动态 VHDX 的 `yugfs.volume` 目录入口）上，默认共用该卷登记的集中管理根（默认 `<卷入口>\.yug`）；主项目位置由用户自由组织，只需与管理根互不嵌套。同时，跨卷/跨进程的卷登记、建卷日志、互斥锁与工作空间租约持久化在宿主登记目录（`volume::registry()`）中，确保未挂载时也能只读查询与恢复：

```text
<宿主登记目录>（volume::registry()）
  <volume-id>.json                    受管卷正式登记记录（原子发布，不覆盖）
  journals\<operation-id>.json        建卷 Volume Operation Journal
  locks\                              跨权限 LockFileEx 文件锁（建卷锁 / 卷管理根锁 / 工作空间锁）
  roots\<sha256(volume-guid)>.json    各卷已登记集中管理根的位置与目录对象 ID
  leases\<sha256(workspace-id)>\      工作空间协作式租约记录与句柄锁

D:\YuG-Workspaces\                    宿主 NTFS 目录（使用受管卷时）
  storage.vhdx                        动态虚拟磁盘文件
  yugfs.volume\                       ReFS 挂载入口（或本地 ReFS 盘根目录）
    Team\Apps\MyApp\                  用户主项目（含 .git、源码、本地缓存）
    .yug\                             引擎登记的集中管理根
      baselines\<repo-key>\<id>\      不可变缓存基线（普通文件只读，禁止构建）
      baseline-records\               Baseline 生命周期记录与读写锁
      workspaces\<repo-key>\<name>\   Git Worktree 源码 + 块克隆独立缓存副本
      records\                        工作空间生命周期记录
```

### 3.2 Baseline 不可变性三层边界与内容完整性校验

由于 Windows ReFS 递归块克隆不存在操作系统级的目录原子快照保证，高并发场景通过不可变 Baseline 解耦读写，并建立三层可验证边界（详见 [Project Profiles](project-profiles.md) 与 [存储引擎](storage-engine.md)）：

```text
已完成构建并停写的来源工作树
  ──(验证活跃构建锁 / 来源稳定性 / BuildFacts)──▶ 同卷受控克隆（Cargo 树内闭环硬链接按 CoW 拆分）
  ──(只读属性保护 + 树元数据签名 + 流式 SHA-256 内容摘要)──▶ 发布不可变 Baseline 版本
  ──(多个 Agent 并发获取共享读锁 + 完整性复核)──▶ 派生独立可写 Worktree 或执行 baseline apply
```

1. **逻辑不可变**：应用层约定 Baseline 发布后只读消费，读取与派生期间持有共享读锁（`BaselineLock`），拒绝并发删除或修改。
2. **文件系统只读属性保护**：发布阶段调用 `set_tree_readonly_verified` 为普通文件设置 `FILE_ATTRIBUTE_READONLY`，防止普通外部程序误写（明确不替代同权限用户的 OS 权限隔离）。
3. **流式 SHA-256 内容完整性清单**：发布阶段通过 `hash_tree_contents_verified` 计算每个条目的 `contentDigest` 与 `fileCount`，在派生与 `baseline apply` 读取前于读锁下强制复核；任何外部篡改（包括同大小、同时间戳改写）均立即阻断并返回 `BASELINE_TAMPERED`，绝不静默消费。

### 3.3 工作空间安全删除、Workspace Lease 与受限 Git 清理

工作空间记录状态（`RecordState`）覆盖 `creating` → `ready`，异常进入 `failed` / `cancelled`，移除进入 `removing`；对外巡检综合实时锁、租约、构建锁与 Git 状态输出 `WorkspaceStatus` 与 `UsageState`（详见 [工作空间生命周期与安全删除](workspace-lifecycle.md)）：

1. **安全删除分级**：
   - **正常安全删除**：严禁整树清空，须依次核验身份锚定、路径嵌套、活跃租约、活跃构建锁、Git 登记与锁定、未提交修改、未跟踪文件、未知忽略文件（如 `.env`）以及 Detached HEAD 持久引用可达性（仅认可 `refs/heads`、`refs/tags`、`refs/remotes`，不以 reflog 作为持久保护）；随后仅精准清理已登记受管缓存（校验 `managed_cache_ids` 与敏感文件）与严格匹配的 `.yugfs-*` 临时对象，再复检状态后调用 `git worktree remove -- <path>`（绝不自动降级为暴力删除）。
   - **`--force` 强制删除**：允许跳过脏工作树、未知忽略文件、未保存 Detached HEAD 与活跃租约/构建锁阻断，但**不可绕过**身份锚定、路径越界/主仓重叠、跨工作空间嵌套、活跃跨进程操作锁与句柄防逃逸删除等基础安全边界。
2. **协作式 `WorkspaceLease`**：支持库内 RAII 句柄锁租约（进程崩溃由内核自动释放）与跨进程 CLI 外部租约（`workspace lease acquire/release/list`，支持可选 `--pid` 存活检测）；明确其属于参与式协调机制，无法拦截未接入协议的任意外部进程。
3. **受限 Git 清理**：`workspace remove` 与 `workspace recover` 严禁自动调用仓库级 `git worktree prune --expire now`，以免误伤同仓其他工具或离线路径上的工作树；如需修剪失效 Git 记录，必须由用户通过独立命令 `yugfs workspace prune-git --dry-run` 预览受影响项（标注 `managedByYugfs`）后再显式执行 `--yes`。

### 3.4 Volume Operation Journal、安全恢复与双侧容量管理

受管动态 VHDX 的创建与运维引入显式持久日志与双侧容量防线（详见 [受管工作卷](volume-manager.md)）：

1. **建卷 Operation Journal 与互斥锁**：建卷前先获取宿主目录级 `HostCreateLock`（`LockFileEx`），在产生任何磁盘副作用前原子写入 `<registry>/journals/<operationId>.json`；随后按 `creating` → `created` → `attached` → `initialized` → `partitioned` → `formatted` → `mounted` → `validating` → `ready` 逐阶段原子推进，异常按是否通过校验分别落入 `failed` 或 `recovery-required`。
2. **保守的 `volume recover`**：始终以实时磁盘与对象身份核验为准（交叉核对 `host_id`、`image_id`、`entry_id`、`VirtualDiskId`、`BusType == 15`、`PartitionStyle == GPT`、`Volume GUID`、`VOLUME_DISK_EXTENTS` 与 ReFS 块克隆能力）；**严禁**自动删除 VHDX、重新格式化、重新分区或强制卸载含用户数据的卷；仅在可证明安全且全部身份匹配时清理创建前过期日志或幂等补写正式登记记录。
3. **双侧容量预检与 VHDX 膨胀检测**：同时评估 ReFS 卷内可用空间与底层宿主 NTFS 剩余空间（防止卷内显示仍有富余但宿主 NTFS 耗尽导致动态 VHDX 扩容失败或脱机），并检测动态 VHDX 宿主分配膨胀（`VHDX_BLOAT`）。已统一接入 `volume create`、`doctor`、`workspace create`、`baseline create` 与 `baseline apply`。

### 3.5 编译期故障注入隔离

为保证崩溃恢复、锁竞争与 I/O 异常路径可确定性回归，核心库内置统一故障注入框架（`crates/core/src/fault.rs`），采用严格的编译期安全隔离：

- 整个 `fault` 模块与 `maybe_fail` 激活分支仅在 `#[cfg(any(test, feature = "fault-injection"))]` 下编译；默认构建与 Release 构建中 `maybe_fail` 内联为空操作 `Ok(())`，**不读取任何环境变量，不保留运行期后门**。
- 故障规则存储于线程局部注册表（`thread_local!`），由不可跨线程移动（`!Send`）的 RAII `FaultGuard` 管理生命周期，避免并发测试串扰或 panic 残留。

### 3.6 正式 JSON Schema 契约与分层 CI

- `yugfs --json` 对外输出遵循 Draft 2020-12 规范 [schemas/yugfs-cli-v1.schema.json](../../schemas/yugfs-cli-v1.schema.json)，覆盖全部 23 项子命令、统一顶层信封（`schemaVersion` / `operationId` / `command` / `success` / `status` / `data` / `error` / `warnings`）与稳定退出码（`0`/`1`/`2`/`3`/`4`/`5`/`130`）；消费方仅依赖结构化字段与错误码，不解析中文展示文案。
- `crates/cli/tests/contract.rs` 在每次构建与 Windows CI（`.github/workflows/ci.yml`）中以纯 Rust 校验器执行全量契约回归；CI 明确区分 NTFS 上运行的 Tier 1 自动化套件（单元测试、安全边界、卷恢复、故障注入与契约测试）与依赖真实 ReFS 硬件/受管卷的 Tier 2 `#[ignore]` 审计清单，不以模拟测试替代真实硬件链路验证。

### 3.7 性能与统计口径分离

引擎在所有计划与结果报告中严格区分以下独立指标，避免误导容量规划：
- **逻辑字节（`logicalBytes`）**：普通文件大小总和（等于 `clonedBytes + writtenBytes + sparseHoleBytes`）；
- **`clonedBytes`**：经 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 块克隆成功的整簇字节（代表共享请求量，不等于净物理节省）；
- **`writtenBytes`**：小文件与非对齐尾部的显式读写字节；
- **`sparseHoleBytes`**：稀疏文件未分配空洞的逻辑字节；
- **卷内空间 vs 宿主空间**：`volumeFreeBytes`（`freeBytes`）为 ReFS 卷内可用空间，`hostAllocatedBytes` / `hostFreeBytes` 反映宿主 NTFS 上的 VHDX 实际分配与宿主剩余空间。
