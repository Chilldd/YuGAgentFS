# 总体系统架构设计

> 配套详细设计：[存储引擎](storage-engine.md) · [Snapshot Engine](snapshot-engine.md) · [Statistics 与性能](statistics-and-performance.md) · [受管工作卷](volume-manager.md) · [工作空间生命周期](workspace-lifecycle.md) · [存储能力解耦（NTFS / ReFS）](storage-capability-decoupling.md)  
> 对外契约与运维：[CLI JSON Schema v1](../../schemas/README.md) · [功能清单](../features.md) · [迁移指南](../guides/migration.md) · [运维与恢复手册](../guides/operations.md)

---

## 1. 核心架构原则

1. **技术栈无关**：Storage Engine 不感知 Git、编程语言、构建工具或 Agent；通用 Workspace Engine 不依赖 Project Profiles、BuildFacts、`.yug-workspace.toml` 或预先创建的 Baseline。
2. **外部工具透明**：绝不修改外部工具命令、环境变量、配置、全局缓存目录或构建产物内容，不拦截运行期读写，不引入常驻后台服务。
3. **存储正确性**：使用真实 Windows ReFS Block Cloning（`FSCTL_DUPLICATE_EXTENTS_TO_FILE`）共享物理数据块；不使用跨工作空间可写硬链接模拟 COW；不跟随未知外部 Junction/Symlink 递归克隆；不将文件级 COW 宣称为 OS 级原子目录快照；不将 `clonedBytes` 等同于净物理节省 `savedBytes`；不静默执行大规模普通物理复制。
4. **性能原则**：进程内批量执行减少重复扫描与子进程开销；对无法共享整簇的小文件跳过无意义的块克隆 IOCTL；默认轻量统计不增加显著耗时；绝不通过削弱安全校验换取性能。

---

## 2. 目标分层架构

```mermaid
flowchart TD
    A["CLI (yugfs) / Rust Library (yugfs-core) / Agent Skill"] --> W["Workspace Engine (derive + create + apply)"]
    W --> G["Git Adapter"]
    W --> SN["Snapshot Engine & Immutable Store"]
    W --> L["Lifecycle, Lease & Recovery"]
    G --> S["Storage Engine (File-level COW / Batch / Hardlink)"]
    SN --> S
    L --> S
    S --> V["Volume Manager (ReFS / VHDX / Capacity / Compact Preflight)"]
    V --> R["Windows ReFS"]
    ST["Statistics (Lightweight + Deep FSCTL_GET_RETRIEVAL_POINTERS)"] -. "贯穿观测" .-> W
    ST -.-> SN
    ST -.-> S
    ST -.-> V
```

### 模块职责与边界

| 模块 | 职责 | 禁止事项 |
|---|---|---|
| **CLI (`crates/cli`)** | 参数解析、控制台取消信号（`Ctrl+C`/`Ctrl+Break`）、统一 `--json` 信封（`schemaVersion: 1`）、退出码映射 | 不复制核心策略，不直接操作磁盘状态 |
| **Workspace Engine (`workspace/{mod,derive.rs,derive/,apply.rs}`)** | 默认通用 Lightweight COW 派生（`--ref`/`--current`/`--snapshot`，支持 Git 仓与非 Git 普通目录）、统一模式与块克隆状态契约（`requestedMode`/`actualMode`/`cloneSupported`/`cloneVerified`/`clonedBytes`/`copiedBytes`）、统一递归敏感文件与临时文件过滤（`derive/policy.rs`）、目标冲突策略与传输（`derive/transfer.rs`）、来源协作 Lease 与基于 `FileIdExtdDirectoryInfo` 的递归元数据指纹（`derive/consistency.rs`）、外部 Worktree 已有目录安全合并与 `apply-intents` 异常恢复（`derive/apply.rs`）与显式 `--mode standard` 兼容 | 不强绑定 Project Profiles / BuildFacts / `.yug-workspace.toml`；无真实块克隆时绝不报告 `lightweight`；外部 Apply 默认 `SkipExisting` 绝不覆盖已有文件或跟踪/暂存路径 |
| **Git Adapter (`workspace/git.rs`)** | 原生 `git worktree add/remove/list`、无外部过滤器详细状态预检（冲突/暂存/未暂存/删除/未跟踪/忽略）、单进程 `git check-attr --stdin -z` 批量属性检查与 `read-tree`/`checkout-index`；所有跟踪源码均交由原生 Git 检出以保证 `.gitattributes`/CRLF/filter/LFS/submodule 等语义绝对正确 | 不对跟踪源码走直接 COW 绕过 Git 检出；不复制 `.git` 元数据；不静默执行全局 `git worktree prune` |
| **Immutable Store & Snapshot (`workspace/{immutable,snapshot,baseline}/`)** | 抽取共享不可变锁（`ImmutableLock`）、原子记录 I/O、防篡改完整性校验与恢复基础设施；提供通用工作空间 Snapshot（含 Git `refs/yugfs/snapshots/<id>` 引用保活与原始只读属性分离恢复）及历史 Baseline 只读兼容 | 不维护两套重复底层设施；不将旧 Baseline 自动解释为完整 Snapshot；不静默消费被篡改快照 |
| **Lifecycle (`workspace/lifecycle/`)** | 持久化工作空间记录（兼容 Git 与非 Git 目录）、协作式 Lease、安全删除保护（脏树/未保存 detached HEAD/未知忽略/活跃租约与构建锁）、异常恢复与受限 `prune-git` | 不以路径前缀作为删除授权；不静默删除用户成果 |
| **Storage Engine (`storage/{mod,execute,batch,path_identity,platform}.rs`)** | 卷能力探测、统一 Windows 路径身份判断（8.3 长短路径/Volume GUID/UNC/扩展长度/Junction/Symlink/挂载点与 128 位 `FILE_ID_INFO`）、文件级 COW/小文件高效复制、稀疏文件、通用闭合硬链接策略、进程内并发批量执行（含父目录句柄锚定缓存）、有界并发安全删树、流式 SHA-256 与只读属性收集/恢复 | 不感知 Git、编程语言或构建工具；不放行树外硬链接或未知重解析点 |
| **Statistics (`stats/{mod,deep}.rs`)** | 轻量操作统计（`OperationStats` 复用 `storage::Counts` + 分阶段耗时）、`FSCTL_GET_RETRIEVAL_POINTERS` 只读深度物理簇探针（硬链接去重 + 区间扫描 + `LCN < 0` 显式归类）与按需全局汇总 | 不引入常驻监控服务；不将 `clonedBytes` 等同于 `savedBytes` |
| **Volume Manager (`volume/`)** | Windows 原生稀疏动态 VHDX 创建/挂载/在线自动空间回收（默认稀疏并兼容既有普通动态 VHDX，通过 `OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS` 打开、通过 `FileCompressionInfo` 精确统计宿主真实物理分配量）、开机自动挂载、Operation Journal、`volume recover`、双侧容量预检与纯只读 `volume compact-preflight` | 不擅自转换已有镜像、不引入常驻服务、不擅自卸载或格式化正在使用的 VHDX |

---

## 3. 仓库代码布局

```text
yug-agents-fs/
  schemas/
    README.md                         # CLI JSON Schema v1 演进规则与退出码规范
    yugfs-cli-v1.schema.json          # Draft 2020-12 正式 CLI JSON Schema
  skills/yugfs/                       # Coding Agent Skill 与错误码/运维速查
  crates/
    core/src/
      lib.rs                          # 公开入口、Error/退出码、编译期隔离 maybe_fail
      fault.rs                        # 仅 #[cfg(any(test, feature = "fault-injection"))] 编译
      storage/
        mod.rs                        # Engine、Request、CloneMode、HardlinkPolicy、Counts
        execute.rs                    # 单树并发执行、暂存发布、闭合硬链接 PreserveInternal/Split
        batch.rs                      # 进程内并发批量计划与执行（含父目录句柄锚定缓存）
        path_identity.rs              # Windows 统一路径规范化与 FILE_ID_INFO 对象身份判断
        platform.rs                   # Win32 句柄锚定、有界并发安全删树、块克隆、硬链接与流式 SHA-256
      stats/
        mod.rs                        # OperationStats、StageTimings、GlobalStats
        deep.rs                       # FSCTL_GET_RETRIEVAL_POINTERS 深度物理簇探针
      volume/
        mod.rs, native.rs, provider.rs, ops.rs, journal.rs, recovery.rs, automount.rs
        capacity.rs                   # 双侧容量预检、VHDX_BLOAT、imageSparse 与物理 Dev Drive
        compact.rs                    # 纯只读安全 Compact 预检（扫描真实注册表 leases/locks）
      workspace/
        mod.rs                        # 统一 Workspace 编排与 Engine 转发入口
        derive.rs                     # 通用零配置 COW 派生编排（--ref/--current/--snapshot/目录派生/dry-run 规划）
        derive/                       # 派生子模块：policy.rs（路径与敏感过滤）、consistency.rs（Lease与递归指纹）、transfer.rs（冲突策略与批量传输）、apply.rs（外部 Worktree Apply）
        git.rs                        # 原生 Git Worktree、DetailedStatus 与批量属性检测
        apply.rs                      # 外部同卷 Worktree 路径安全解析与兼容 Baseline 应用
        immutable/                    # Baseline 与 Snapshot 共享底层（lock/record_io/integrity/recovery）
        snapshot/                     # 通用工作空间 Snapshot Engine 与版本化 Manifest
        baseline/                     # 历史 Baseline 兼容模块（复用 immutable/）
        lifecycle/                    # 工作空间记录、Lease、安全删除、恢复与受限 prune-git
        profiles.rs, profiles/        # 已降级为可选兼容的旧项目配置/构建缓存辅助逻辑
    cli/src/
      main.rs, workspace_cli.rs, snapshot_cli.rs, baseline_cli.rs
```

---

## 4. 安全模型与可信边界摘要

1. **句柄锚定与路径防逃逸**：所有源、目标、受管入口与暂存对象通过逐级 `Chain::open` 与文件对象 ID 锚定，防并发换链、路径穿越与目录嵌套。
2. **敏感文件与外链隔离**：通用派生与快照内置跳过/拒绝 `.git`、`.env*`、`*.pem`/`*.key`/`*.pfx`/`*.p12`/`*.p8`/`*.jks`/`*.keystore`/`id_*` 等敏感文件；树外硬链接、外部 Junction/Symlink 与未知重解析点一律拒绝，绝不跨工作空间共享可写硬链接。
3. **非原子快照与协作锁边界**：文件级 COW 不提供 OS 级原子目录快照；`--current` 依赖采集前后树指纹与 HEAD 复核、`snapshot create` 额外要求 `--source-stable` 声明，中途变更立即拒绝 `SOURCE_CHANGED`。
4. **不可变 Snapshot 防篡改**：默认发布时全量 SHA-256 + 清单摘要投影 + 只读保护，派生与恢复前在共享读锁下复核；绝不仅凭文件大小、mtime 或只读位证明完整性。
5. **故障注入编译期物理隔离**：`fault.rs` 仅在测试或显式启用 `fault-injection` feature 时编译，Release 构建零暴露。
