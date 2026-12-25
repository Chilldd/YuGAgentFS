# YuG-Agents-FS (YuGFS)

面向多 Agent 并行开发与本地工程师的 **Windows ReFS 通用轻量化工作空间引擎**。

YuGFS 基于 Windows ReFS Copy-on-Write（Block Cloning）能力，快速派生独立可写的工作空间（同时支持 Git 仓库与普通非 Git 目录），在**不改变原有开发流程、不破坏文件与 Git 语义、不干预外部工具全局缓存**的前提下，显著降低多工作空间并行开发产生的重复物理存储占用。

> **核心定位**：YuGFS 不负责理解和优化每一种构建工具。外部工具（官方 Cargo、`huacnlee/cargo`、`sccache`、NSH、.NET、npm、pnpm 等）完全按原有方式运行；YuGFS 负责以尽可能低的存储与时间成本，派生、管理、快照、恢复与观测独立工作空间。

---

## 核心特性

- **通用 COW 工作空间（默认 Lightweight，无需配置与 Baseline）**：技术栈无关，无需编写 `.yug-workspace.toml` 或提前创建 Baseline，直接 `yugfs workspace create --name agent-a` 即可派生独立可写工作空间。
- **明确的派生语义与 Git 正确性**：
  - `--ref <rev>`（默认 `HEAD`）：跟踪源码一律交由原生 Git 检出，保障 CRLF/LF、`.gitattributes`、clean/smudge filter、LFS、submodule、sparse-checkout 与大小写语义正确；默认 `inherit_ignored = None`，未继承额外文件时如实报告 `actualMode: "standard"` 与 `cloneVerified: null`，绝不虚报 COW 收益；
  - `--current`：在协作式来源 Lease 与递归元数据稳定性指纹复核下捕获当前源码修改与允许继承的未跟踪/ignored 文件，上层计划与底层递归遍历统一应用敏感文件与临时锁文件过滤；
  - `--snapshot <name|id>`：从不可变工作空间快照重复派生，物化发布前对暂存树二次校验 SHA-256；
  - `--mode standard`：保留作为显式兼容选项（不支持 COW 或跨卷时明确报错，不静默大规模复制）。
- **外部 Worktree 安全应用（`workspace apply`）**：默认采用 `SkipExisting` 冲突策略，结合目标 HEAD、Index、磁盘已有文件/目录及祖先路径检查，绝不覆盖、删除或修改外部 Worktree 中的已有用户文件。
- **外部工具透明共存**：不修改外部工具命令、环境变量、配置或全局缓存；已验证官方 Cargo、`huacnlee/cargo`、`sccache`、NSH、npm、pnpm 与未知技术栈/普通目录（本机未安装原生 .NET 7/8 SDK，仅验证了 .NET 11 SDK + 7/8 Runtime，原生 .NET 7/8 SDK 兼容待对应环境补充）。
- **不可变工作空间 Snapshot**：按需保存完整允许继承的工作空间状态（`snapshot create/list/info/restore/remove/prune/recover`），支持 Git 提交引用保活（`refs/yugfs/snapshots/<id>`）、原始只读属性与保护只读属性分离、流式 SHA-256 防篡改校验（`SNAPSHOT_TAMPERED`）。
- **真实物理存储收益与本地历史可观测性（`stats` / `stats summary` / `stats compare`）**：默认轻量统计零额外扫描开销；`--deep` 基于 `FSCTL_GET_RETRIEVAL_POINTERS` 只读物理簇探针，按文件 ID 去重硬链接，严禁将 `clonedBytes` 等同于净物理节省。实测 10 工作空间逻辑 320.9 MiB，去重物理簇恒定 **32.4 MiB（节省 ~90%）**；新增本地 SQLite 统计历史库（`<YUGFS_HOME>/stats/observability.sqlite3`，支持 `YUGFS_STATS=off` 关闭），提供 `yugfs --version` 构建身份、操作历史聚合、容量/深度采样持久化、nearest-rank P50/P95/P99 版本对比、流式导出与裁剪，且统计异常绝不阻断核心业务。
- **Windows 原生受管工作卷与 VHDX 膨胀诊断**：纯 Rust 调用 Win32 + WMI 管理动态 ReFS VHDX、开机自动挂载、`volume recover` 与纯只读 `volume compact-preflight` 安全预检。
- **严格安全边界与全生命周期恢复**：逐级句柄锚定防换链，内置拒绝 `.git`/`.env*`/密钥、外部硬链接与外部重解析点；支持协作式 Lease、`workspace recover`、受限 `workspace prune-git`、`--dry-run`、`--json`（`schemaVersion: 1`）与 Rust Library API。

---

## 快速上手

### 1. 构建与环境检查

环境要求：Windows 11 + ReFS（物理 Dev Drive 或受管动态 VHDX）、`PATH` 中的 Git、Rust 工具链（从源码构建时需要）。

```powershell
cargo test --workspace --locked
cargo build --release --locked
cargo install --path crates/cli --locked --force

# 查看版本与构建身份、检查当前卷 ReFS 块克隆能力、权限、Git 与受管卷容量/膨胀状态
yugfs --version --json
yugfs doctor
```

### 2. 准备受管 ReFS 工作卷（已有物理 Dev Drive 可跳过）

```powershell
# 管理员终端执行一次：创建动态 VHDX 并挂载到 D:\YuG-Workspaces\yugfs.volume（推荐 --auto-mount）
yugfs volume create D:\YuG-Workspaces --size 100GB --auto-mount
```

### 3. 创建与管理轻量化工作空间（普通用户终端即可）

```powershell
# 默认轻量化工作空间（基于 HEAD，无需配置与 Baseline）
yugfs workspace create --name agent-a --dry-run --json
yugfs workspace create --name agent-a

# 指定 Git 版本并新建分支
yugfs workspace create --name agent-b --ref develop --new-branch feat/b

# 派生当前已停写工作空间状态（含允许继承的未跟踪/ignored 文件，自动跳过敏感文件）
yugfs workspace create --name agent-c --current --inherit-ignored safe

# 创建完成后，直接在目标目录运行原有开发命令（Cargo / dotnet / npm / pnpm 等）
# 为外部工具（如 T3 Code）已创建的同卷 Worktree 安全应用非跟踪状态：
yugfs workspace apply --worktree <path> --source . --dry-run --json
```

### 4. Snapshot、真实物理统计与安全清理

```powershell
# 按需创建工作空间快照并派生/恢复
yugfs snapshot create --name v1 --source . --source-stable --json
yugfs workspace create --name agent-d --snapshot v1
yugfs snapshot info v1 --verify --json
yugfs snapshot prune --keep 5 --dry-run

# 查看整体存储统计与深度物理簇共享（只读，同时支持外部 Git worktree 共享/独占对比）
yugfs stats --json
yugfs stats --deep --json
yugfs workspace stats agent-a --deep --json
yugfs workspace stats . --deep --json

# 外部 Worktree 结算前归档最终物理簇与容量快照（可配到 T3 runOnSettle）
yugfs workspace settle --worktree . --deep --json

# 本地历史统计、显式容量/深度采样、版本对比与流式导出
yugfs stats status --json
yugfs stats summary --days 7 --group-by version --json
yugfs stats history --limit 20 --json
yugfs stats versions --json
yugfs stats compare 0.1.0 0.1.1 --operation workspace.remove --json
yugfs stats sample --repo . --deep --json
yugfs stats capacity --days 7 --json
yugfs stats export --days 30 --format jsonl
yugfs stats prune --before 2026-01-01 --dry-run --json

# VHDX 膨胀诊断与安全 Compact 只读预检（绝不擅自卸载/压缩）
yugfs volume compact-preflight <volume-id> --json

# 安全移除与异常恢复
yugfs workspace remove agent-a --dry-run
yugfs workspace remove agent-a
yugfs workspace recover --dry-run
```

---

## 能力边界与性能说明

- **ReFS 使用条件**：块克隆要求来源与目标位于同一支持 `FILE_SUPPORTS_BLOCK_REFCOUNTING` 的 ReFS 卷（物理 Dev Drive 或受管动态 VHDX）；不支持 COW 时明确报告原因，可使用 `--mode standard` 兼容。
- **文件语义与安全边界**：ReFS 块克隆是文件级操作，不提供 OS 级原子目录快照；来源目录内闭合硬链接默认采用 `preserve-internal`（源目标写隔离且目标内重建硬链接）；指向外部的硬链接（如 pnpm 指向外部 `.pnpm-store`）与外部 Junction/Symlink 会被安全拒绝，绝不递归克隆外部缓存。敏感文件过滤覆盖 `.git`、`.env*`、`.ssh`/`.aws` 及常见私钥/凭据文件名与扩展名，不宣称能识别所有秘密信息。递归元数据指纹不替代全量内容校验，协作 Lease 无法阻止未遵守协议的外部进程；Snapshot 的只读属性与 SHA-256 校验用于防误写与篡改检测，不构成同权限恶意进程隔离机制。
- **性能特征**：ReFS COW 文件在顺序读等路径存在轻度固有开销（32 MiB 交错实测顺序读 19.8 vs 24.4 ms，随机读与整体覆盖区间重叠）；大目录全量 SHA-256 校验耗时显著高于 COW 派生本身，详见 [Statistics 与性能实测](docs/design/statistics-and-performance.md)。

---

## 文档导航

完整文档位于 [docs/README.md](docs/README.md)：

| 分类 | 入口文档 | 说明 |
|---|---|---|
| **使用与迁移** | [快速上手](docs/guides/getting-started.md) · [CLI 命令参考](docs/guides/cli-reference.md) · [日常运维与恢复](docs/guides/operations.md) · [迁移与架构变更指南](docs/guides/migration.md) | 零配置上手、全量 CLI 契约、VHDX Compact 预检与旧 Baseline/Profiles 迁移 |
| **产品与规划** | [功能清单](docs/features.md) · [产品需求文档](docs/requirements.md) · [路线图与剩余风险](docs/roadmap.md) | 全量能力清单、核心原则、验收结果与后续演进方向 |
| **架构设计** | [总体系统架构](docs/design/architecture.md) · [存储引擎](docs/design/storage-engine.md) · [Snapshot Engine](docs/design/snapshot-engine.md) · [Statistics 与性能](docs/design/statistics-and-performance.md) · [统计与可观测性设计](docs/design/statistics-and-observability.md) · [受管工作卷](docs/design/volume-manager.md) · [生命周期](docs/design/workspace-lifecycle.md) | 分层架构、共享不可变基础设施、物理簇探针、本地 SQLite 统计与实测数据 |
| **Agent Skill** | [skills/yugfs/SKILL.md](skills/yugfs/SKILL.md) | 面向 Coding Agent 的新版通用轻量化工作空间操作规范 |
| **实验与归档** | [通用 COW 专题实验](docs/experiments/architecture-decision.md) · [Phase 4 正式实测数据](benchmarks/results/phase4-formal/phase4_stacks_and_perf.json) · [历史归档](docs/archive/README.md) | 架构重构决策依据与完整可追溯原始数据 |
