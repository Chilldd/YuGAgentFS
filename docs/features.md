# YuG-Agents-FS 功能清单

> 当前版本状态：已完成 **M1–M4 基础与安全加固** 及 **完整通用 COW 产品架构重构（Phase 1–5）**——实现技术栈无关的通用 Storage Engine、默认 Lightweight 通用 Workspace Engine、不可变 Snapshot Engine（与 Baseline 共享 `workspace/immutable/`）、统一 Statistics（轻量 + `FSCTL_GET_RETRIEVAL_POINTERS` 深度物理簇探针）、Volume Compact 安全预检及旧架构精简。<br>
> 目标平台：Windows 11 + ReFS（物理 Dev Drive 或受管动态 VHDX）。

---

## 1. 模块能力总览

### 1.1 Storage Engine（技术栈无关的通用文件级 COW）

| 功能项 | 状态 | 说明 |
|---|---|---|
| **ReFS 能力探测 (`probe` / `inspect_volume`)** | 已实现 | 基于真实卷 GUID、文件系统、簇大小与 `FILE_SUPPORTS_BLOCK_REFCOUNTING` 判定 |
| **通用文件级 COW 与小文件策略** | 已实现 | 同卷整簇优先 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` + 尾部读写；不足阈值/纯小文件目录直接高效复制、跳过无意义 IOCTL，不因单文件拖垮整批 |
| **通用闭合硬链接策略 (`HardlinkPolicy`)** | 已实现 | 支持 `Reject`（独立 `clone` 默认）、`SplitInternal` 与 `PreserveInternal`（主成员 COW/复制到目标新文件后，通过 `NtSetInformationFile(FileLinkInformation)` 纯句柄在目标内重建硬链接，保留别名语义且源目标完全写隔离）；树外硬链接一律拒绝 `UNSUPPORTED_FILE` |
| **进程内并发批量执行 (`plan_batch` / `execute_batch`)** | 已实现 | 单次根链与卷能力探测、实例级线程池并发执行、暂存原子发布、可选顺带收集 `original_readonly_paths` |
| **稀疏文件、只读收集/恢复与流式 SHA-256** | 已实现 | 保留 `FILE_ATTRIBUTE_SPARSE_FILE` 与空洞布局；支持含闭合内部硬链接树的 `hash_tree_contents_with_hardlinks` 及 `collect_readonly_paths` / `restore_readonly_flags` |
| **路径安全与故障注入隔离** | 已实现 | 逐级句柄锚定防换链，拦截越界/嵌套/ADS/显式 DACL/未知重解析点；`fault.rs` 仅编译于测试/特性 |

### 1.2 Workspace Engine & Git Integration（默认 Lightweight，无需配置与 Baseline）

| 功能项 | 状态 | 说明 |
|---|---|---|
| **默认通用轻量化工作空间 (`workspace create`)** | 已实现 | 默认 `Mode::Lightweight`，无需 `.yug-workspace.toml`、Project Profiles、BuildFacts 或 Baseline；同时支持 **Git 仓库** 与 **普通非 Git 目录** |
| **三种互斥派生语义** | 已实现 | `--ref <rev>`（默认 `HEAD`，所有跟踪源码交由原生 Git 检出保证 CRLF/attributes/filter/LFS/submodule/大小写正确；未继承额外文件时如实报告 `actualMode: "standard"`、`cloneVerified: null`）、`--current`（协作 Lease 与递归元数据指纹复核下捕获工作树修改/删除及允许继承的未跟踪/ignored 文件，拒绝冲突 Index 与中途变更）、`--snapshot <target>`（共享读锁下从快照派生，发布前对暂存树二次校验 SHA-256） |
| **显式兼容模式 (`--mode standard`)** | 已实现 | 降为显式兼容选项，用于不支持 COW、跨卷或显式要求普通 Git Worktree 的场景；`workspace derive` 保留为兼容别名 |
| **外部 Worktree 安全应用 (`workspace apply`)** | 已实现 | 复用单跳受限 Junction 解析，默认采用 `SkipExisting` 冲突策略并同时检查目标 HEAD、Index、磁盘已有文件/目录及祖先路径，绝不覆盖、删除或修改已有用户文件，且统一应用递归敏感文件过滤与来源一致性校验 |
| **全生命周期、Lease 与安全删除** | 已实现 | 完整复用 `list`、`info`、`remove`、`recover`、`lease` 与受限 `prune-git`；兼容 Git 与非 Git 普通目录工作空间 |

### 1.3 Snapshot Engine & Shared Immutable Store

| 功能项 | 状态 | 说明 |
|---|---|---|
| **共享不可变基础设施 (`workspace/immutable/`)** | 已实现 | 抽取 `ImmutableLock`（共享读锁/排他写删锁）、原子记录 I/O、`VerifyMode`、防篡改清单摘要与恢复原语，供 Snapshot 与 Baseline 共用 |
| **通用工作空间快照 (`snapshot *`)** | 已实现 | 支持 `create`、`list`、`info(--verify)`、`restore`（默认新建工作空间）、`remove`、`prune(--keep)`、`recover`，版本化 `SnapshotManifest`（v1） |
| **Git 对象保活与原始只读属性分离** | 已实现 | 主仓维护隐藏引用 `refs/yugfs/snapshots/<id>` 防止 `git gc` 回收提交（删快照同步清理）；发布时记录 `originalReadonlyPaths`，恢复时先清保护只读再精确恢复原始只读文件 |
| **防篡改强校验与历史 Baseline 兼容** | 已实现 | 默认发布与读取前全量 SHA-256 + 清单摘要校验（检测同大小同时间戳篡改报 `SNAPSHOT_TAMPERED`）；旧 `.yug/baselines/` 物理隔离且 100% 保持只读可读与兼容 |

### 1.4 Unified Statistics（轻量 + 深度物理簇探针）

| 功能项 | 状态 | 说明 |
|---|---|---|
| **轻量操作统计 (`OperationStats`)** | 已实现 | 内嵌于派生/快照报告，零额外扫描成本，记录文件分类、字节明细、分阶段耗时及跳过/回退原因 |
| **深度物理簇分析 (`stats --deep` / `workspace stats --deep`)** | 已实现 | 基于 `FSCTL_GET_RETRIEVAL_POINTERS` 只读分页查询，按 `(volume_serial, file_id)` 去重硬链接，区间扫描计算独占/共享/去重物理簇，显式分离 `LCN < 0`（稀疏/未落盘），严禁将 `clonedBytes` 等同于 `savedBytes` |
| **按需全局汇总 (`yugfs stats`)** | 已实现 | 无常驻服务，按需聚合工作空间、快照、旧基线、ReFS 卷空间与 VHDX 宿主占用 |

### 1.5 Volume Manager（受管工作卷与 VHDX 诊断）

| 功能项 | 状态 | 说明 |
|---|---|---|
| **原生动态 VHDX 管理与恢复** | 已实现 | 纯 Rust Win32 + WMI 实现 `volume create`、`list`、`info`、`mount`、`automount`、`recover` 与 Operation Journal |
| **双侧容量、属性识别与 Compact 安全预检** | 已实现 | 评估 ReFS 卷内与宿主 NTFS 双侧空间、`VHDX_BLOAT`、`imageSparse` 与 `isPhysicalDevDrive`；新增纯只读 `volume compact-preflight`（核验管理员权限、注册表真实活跃租约/锁与膨胀比，严禁擅自卸载/压缩） |

---

## 2. 外部工具透明兼容性实测矩阵（Phase 4 真机 ReFS 验收）

| 场景 | 正确性 | 实测存储与性能说明 |
|---|---|---|
| **官方 Cargo（1.96.0）** | **PASS** | 派生 608–655 ms（克隆 1.46 MiB），并行 `cargo run` 170 ms，独立输出，删 A 后 B 正常 |
| **`huacnlee/cargo`（0.103.0-6）** | **PASS** | 透明共存，未触碰全局 `$CARGO_HOME/targets/`，原生 Worktree 108.4 ms vs COW 172.5 ms |
| **`sccache`（0.21.0）** | **PASS** | 局部 `RUSTC_WRAPPER=sccache` 共存，COW 运行 334.9 ms |
| **NSH 受控副本（`af51d36`）** | **PASS** | 冷构建 75.06 s → 派生 1.35 s（克隆 1.27 GiB）→ 构建 **7.46 s**，4 个产物 SHA-256 一致 |
| **.NET 7 / .NET 8** | **部分验证** | 本机无原生 .NET 7/8 SDK（仅安装 9/10/11 SDK + 7/8 Runtime）；经原生 `dotnet restore` 后并行 `build`/`test` 通过；原生 .NET 7/8 SDK 兼容待对应环境补充 |
| **npm（11.16.0）** | **PASS** | 派生 648.9 ms 后直接 `npm run build` 通过 |
| **pnpm（10.11.0）** | **PASS** | 正确拒绝指向外部 store 的硬链接（`UNSUPPORTED_FILE`）；默认 `--ref` 派生后原生 `pnpm install --offline` 558.6 ms 透明共存 |
| **未知技术栈 / 普通非 Git 目录** | **PASS** | 无配置无 Baseline，派生 84.1 ms（克隆 4 MiB），敏感文件自动过滤，`stats --deep` 43.9 ms |

---

## 3. 明确安全边界与非目标

- **同卷 ReFS 约束**：COW 块克隆要求来源与目标位于同一支持块克隆的 ReFS 卷；不支持 COW 时明确报告，不静默大规模复制（需兼容普通目录/跨卷时使用 `--mode standard`）。
- **非 OS 级原子目录快照**：文件级 COW 依赖 `--source-stable` 与前后树签名复核，协作锁无法阻止未接入协议的外部进程；Snapshot 不捕获进程内存或项目外全局缓存。
- **非安全沙箱与无常驻服务**：不隔离同权限跨目录访问，不引入自定义文件系统驱动、后台监控或自动去重服务、自研编译缓存系统或 GUI。
