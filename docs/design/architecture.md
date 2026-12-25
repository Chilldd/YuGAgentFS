# 总体系统架构设计

> 配套详细设计：[存储引擎](storage-engine.md) · [受管工作卷](volume-manager.md) · [Project Profiles](project-profiles.md)  
> 历史基线归档：[M0 设计与验证基线](../archive/milestones/m0-design-and-validation-baseline.md)

---

## 1. 架构原则与分层

`YuG-Agents-FS` 采用严格的职责分层：策略规划与文件执行分离、业务语义与平台系统调用分离、CLI 表现层与核心库单向依赖。

```mermaid
flowchart TD
    A["开发者 / Coding Agent / 上层工具 (YuG-Git, YuG-Loop)"] --> B["CLI (yugfs) / Rust Library (yugfs-core)"]
    B --> W["Workspace Manager"]
    B --> V["Volume Manager"]
    B --> S["Storage Engine"]
    W --> V
    W --> G["Git Adapter"]
    W --> P["Project Profiles & BuildFacts"]
    W --> L["Baseline Manager"]
    W --> R["Lifecycle & Recovery"]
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
| **Workspace Manager** | 协调 Git、Profiles、Baseline 与 Storage；冻结继承计划、管理跨权限协调锁与生命周期状态 | 不在编排层硬编码构建工具细节或 Win32 调用 |
| **Git Adapter** | 解析目标 OID、无外部过滤器只读预检、原生 `git worktree add/remove/list` 与冲突校验 | 不解释构建缓存语义，不复制 `.git` 内部文件 |
| **Project Profiles** | 无副作用发现多项目与任务、合并 `.yug-workspace.toml`、采集并校验 `BuildFacts`、处理 pnpm 联接与路径修正 | 不执行仓库脚本，不直接选择平台 API |
| **Baseline Manager** | 发布不可变缓存基线、维护树签名与清单、管理共享读锁与淘汰/恢复 | 不允许在基线目录原地构建，不自动回写 Agent 修改 |
| **Lifecycle & Recovery** | 持久化操作记录、工作空间查询/安全移除、异常中断后的归属核验与安全清理 | 不以路径前缀或目录名作为删除授权，不静默清理用户成果 |
| **Volume Manager** | 通过 Win32 + WMI 原生创建动态 VHDX、初始化 GPT、格式化 ReFS、目录挂载与身份核验 | 不调用外部磁盘脚本，不接管用户已有分区 |
| **Storage Engine** | 真实卷能力探测、单线程扫描、实例级多线程块克隆/复制、稀疏文件、句柄锚定安全校验、暂存与发布 | 不感知 Git、语言、项目或 Agent |

---

## 2. 仓库代码布局

产品 Cargo Workspace 仅包含 `crates/core`（`yugfs-core`）和 `crates/cli`（`yugfs`），与 `benchmarks/` 实验资产完全解耦：

```text
yug-agents-fs/
  Cargo.toml
  crates/
    core/
      src/
        lib.rs                      # 公开入口、统一 Error 与退出码映射
        storage/
          mod.rs                    # Engine、Request、Plan、CloneMode、统计契约
          execute.rs                # 并发调度、暂存发布、取消清理、树内硬链接 CoW 拆分
          platform.rs               # Win32 句柄锚定、块克隆 IOCTL、稀疏区间与特殊文件检查
        volume/
          mod.rs                    # 受管卷登记、list/info/create/mount 与安全重挂
          native.rs                 # Win32 虚拟磁盘与挂载点绑定
          provider.rs               # Windows Storage WMI (MSFT_Disk/Volume) 封装
        workspace/
          mod.rs                    # Workspace 创建规划、init 与总编排
          git.rs                    # 原生 Git Worktree 与无副作用预检
          lifecycle.rs              # 生命周期记录、跨权限锁、安全移除与异常恢复
          baseline.rs               # 不可变 Baseline 发布、读锁、prune 与恢复
          profiles.rs               # 多项目发现、.yug-workspace.toml 解析与任务规划
          profiles/
            build_facts.rs          # 工具链、锁图与活跃锁 BuildFacts 采集与校验
            pnpm.rs                 # 受控 pnpm 内部 Junction 重建与元数据路径修正
    cli/
      src/
        main.rs                     # 入口、doctor/clone/volume 调度、统一 JSON 包装与退出码
        workspace_cli.rs            # init 与 workspace 子命令实现
        baseline_cli.rs             # baseline 子命令实现
  benchmarks/                       # 实验脚本、夹具与历史原始批次（非运行时依赖）
  docs/                             # 分类文档中心
```

---

## 3. 核心机制设计

### 3.1 同卷集中管理布局

同一支持块克隆的 ReFS 卷（无论是物理 Dev Drive 还是受管动态 VHDX 的 `yugfs.volume` 目录入口）上，默认共用该卷登记的集中管理根（默认 `<卷入口>\.yug`），主项目位置由用户自由组织，只需与管理根互不嵌套：

```text
D:\YuG-Workspaces\                    宿主 NTFS 目录（使用受管卷时）
  storage.vhdx                        动态虚拟磁盘文件
  yugfs.volume\                       ReFS 挂载入口（或本地 ReFS 盘根目录）
    Team\Apps\MyApp\                  用户主项目（含 .git、源码、本地缓存）
    .yug\                             引擎登记的集中管理根
      baselines\<repo-key>\<id>\      不可变缓存基线（只读，禁止构建）
      workspaces\<repo-key>\<name>\   Git Worktree 源码 + 块克隆独立缓存副本
      staging\                        按 operationId 隔离的临时发布目录
      records\                        工作空间与基线生命周期记录及跨权限锁
```

### 3.2 不可变 Baseline 与读锁模型

由于递归块克隆不存在操作系统级的目录原子快照保证，高并发场景通过不可变 Baseline 解耦读写：

```text
已完成构建并停写的来源工作树
  ──(验证锁/签名/BuildFacts)──▶ 同卷 staging 块克隆（Cargo 树内闭环硬链接按 CoW 拆分）
  ──(校验树签名 + 生成清单)──▶ 发布不可变 Baseline 版本
  ──(多个 Agent 并发获取共享读锁)──▶ 派生独立可写 Git Worktree + 块克隆缓存副本
```

- 读取期间持共享读锁，拒绝并发删除该 Baseline；
- 派生完成后的工作空间副本在物理块上采用写时复制，后续写入、删除或 `cargo clean` 均与基线及其他工作空间完全隔离；
- 依赖变更后在独立目录重建并发布新版本 Baseline，旧版本在无活跃读锁时由 `baseline prune` / `remove` 显式回收。

### 3.3 生命周期状态机与恢复边界

工作空间逻辑状态：`Creating` → `Cloning` → `Validating` → `Ready`；失败转 `Failed`，移除转 `Removing` → `Removed`。

1. **先落记录，后产生副作用**：分配 `operationId` 与 `workspaceId` 并写入记录后再执行 `git worktree add` 与缓存发布。
2. **身份锚定删除**：`workspace remove` 仅按登记 ID 定位，逐项核验仓库标识、Git Worktree 登记、受管父目录、实际卷 GUID 与目录对象 ID；任何同名重建、路径互换、嵌套或外链冲突均立即阻断。
3. **保守恢复**：`recover` 仅清理可证明归属且未完成发布的残缺对象与孤立暂存目录；对 `Ready`、持锁中或含未提交修改的工作空间默认保护；若检测到记录文件损坏，暂停孤立临时清理以防误删。

### 3.4 性能与统计口径分离

引擎在所有计划与结果报告中严格区分以下独立指标，避免误导容量规划：
- **逻辑字节**：普通文件大小总和（等于 `clonedBytes + writtenBytes + sparseHoleBytes`）；
- **`clonedBytes`**：经 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 块克隆成功的整簇字节（代表共享请求量，不等于净物理节省）；
- **`writtenBytes`**：小文件与非对齐尾部的显式读写字节；
- **卷内空间 vs 宿主空间**：`freeBytes` 为 ReFS 卷内可用空间，`hostAllocatedBytes` / `hostFreeBytes` 反映宿主 NTFS 上的 VHDX 分配与宿主剩余空间。
