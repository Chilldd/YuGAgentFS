# 待开发清单与路线图

> 更新时间：2026-12-25<br>
> 当前里程碑进度：**M0（实验验证）✓ → M1（存储与受管卷）✓ → M2（工作空间与 Profiles）✓ → M3（不可变 Baseline 与生命周期恢复）✓ → M4（安全加固、正式契约与工程质量完善）✓ → 通用 COW 架构重构与稳定性收尾/性能优化（稀疏 VHDX 在线自动回收、统一 Windows 路径身份、External Apply 强化、统一模式契约、10 工作空间删除加速 8.8x–11x）✓ → 下一步：M5 Standard 模式与 ReFS 解耦 & 长周期/重启硬件验证**

---

## P0 · 最高优先级 · 稀疏 VHDX 在线自动回收（核心集成与三轮 CLI 对照已完成）

- [x] **正式集成稀疏 VHDX 在线自动空间回收至 Volume Manager**：受管 ReFS 工作卷保持正常读写挂载、无需常驻服务即可通过操作系统原生路径自动将已释放空间归还宿主磁盘。

### 实现与实测结果摘要

- [x] **新卷创建、挂载与兼容**：`yugfs volume create` 默认创建稀疏动态 VHDX（支持 `--sparse` / `--no-sparse` 显式控制），创建后通过父目录锚定对象 ID 校验设置 `FSCTL_SET_SPARSE`，建卷、重开、手动挂载、开机自动挂载、容量探测与 `volume recover` 统一按镜像稀疏属性自动选用 `OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS`（`0x400`）或普通动态 VHDX 参数；既有普通动态 VHDX 保持原样兼容，绝不擅自转换。
- [x] **三指标分离与真实宿主分配统计**：`volume list/info`、`doctor` 与 `capacity` 分别统计 `volumeUsedBytes`（卷内使用量）、`imageLength`（镜像逻辑大小）与 `hostAllocatedBytes`（基于 `FileCompressionInfo` / `GetCompressedFileSizeW` 的真实宿主分配量）。
- [x] **正式 CLI 三轮对照实验与共享块完整性验证**：使用 Release 版 `yugfs.exe` 在独立隔离 52 GiB ReFS 稀疏卷 vs 普通动态卷执行三轮 `512 MiB` 写入/删除/25 秒自然回收对照（详见 [online-reclaim.md](experiments/online-reclaim.md) 与 [report-verify-b5dbf472.json](../benchmarks/results/stabilization-perf/report-verify-b5dbf472.json)）：
  - 稀疏卷三轮分别在线回收 `479.1`、`479.3`、`479.8 MiB`，三轮后宿主实际分配仅 `171.0 MiB`（`imageLength = 2116.0 MiB`），卸载后 `yugfs volume mount` `0.363s` 重挂成功，且 64 MiB COW 共享文件及两个克隆副本 SHA-256 100% 完好；
  - 普通动态卷三轮后膨胀至 `2116.0 MiB`（0 回收，为稀疏卷 12.4x）。
- [ ] **剩余长周期与极端环境专项验证**：真实 OS 重启后的开机自动挂载端到端复核、多日高并发构建下的长期碎片与膨胀演化曲线、极端宿主低磁盘空间及不支持稀疏宿主文件系统下的专项回归。

---

## 1. 里程碑总览

| 里程碑 | 核心目标 | 当前状态 | 关键记录 |
|---|---|---|---|
| **M0** | ReFS 可行性验证、缓存因果对照、API 审查与原生卷实验 | 已完成（已归档） | [archive/README.md](archive/README.md) |
| **M1** | 独立 Storage Engine、Windows 原生 Volume Manager、`yugfs` 基础 CLI | 已完成 | [m1-acceptance.md](work-logs/m1-acceptance.md) · [m1-final.md](work-logs/m1-final.md) |
| **M2** | 原生 Git Worktree、`init`、Project Profiles 自动识别与受控缓存继承 | 已完成 | [m2-workspace.md](work-logs/m2-workspace.md) |
| **M3** | 工作空间生命周期与异常恢复、不可变 Baseline、完整 `.yug-workspace.toml`、稀疏文件、pnpm 联接恢复、Cargo 树内硬链接 CoW 拆分、跨权限锁、`doctor` 诊断、开机自动挂载与外部 Worktree `baseline apply` | 已完成 | [m3-baseline-and-hardening.md](work-logs/m3-baseline-and-hardening.md) |
| **M4** | 安全加固与工程质量完善（安全删除与 Lease、受限 Git 清理、Volume Operation Journal 与恢复、双侧容量预检、Baseline 内容完整性、核心模块拆分、统一故障注入、正式 JSON Schema v1 与 Windows CI） | 已完成 | [m4-security-hardening.md](work-logs/m4-security-hardening.md) |
| **通用 COW 重构与稳定性收尾/性能优化** | 技术栈无关通用 Storage/Workspace Engine、默认 Lightweight 切换、Snapshot Engine 与共享 `immutable/`、统一 Statistics、`volume compact-preflight`、**统一 Windows 路径身份与 CI 修复**、**External Apply 已有目录安全合并与 `apply-intents` 恢复**、**统一模式/克隆状态契约**、**稀疏 VHDX 在线自动回收**、**10 工作空间删除加速 8.8x–11x 与创建提速** | 已完成（原生 .NET 7/8 SDK 与真实 OS 重启待对应环境补测） | [architecture-decision.md](experiments/architecture-decision.md) · [statistics-and-performance.md](design/statistics-and-performance.md) · [online-reclaim.md](experiments/online-reclaim.md) · [migration.md](guides/migration.md) |
| **M5** | **Standard 模式与 ReFS 解耦（NTFS 支持）**：让纯 Git Worktree 的 `standard` 模式可在普通 NTFS 等常规卷运行，仅 `lightweight` 块克隆路径强依赖 ReFS | **设计已完成，待排期实现** | [storage-capability-decoupling.md](design/storage-capability-decoupling.md) |

---

## 2. M4 进展与剩余交付清单

### P0 · M4 安全加固与工程质量完善（已完成）

- [x] **正式 JSON Schema 契约文件与自动化回归**：产出 Draft 2020-12 正式契约 [schemas/yugfs-cli-v1.schema.json](../schemas/yugfs-cli-v1.schema.json) 与 [schemas/README.md](../schemas/README.md)，覆盖全部 35 个子命令（含 `workspace apply` / `workspace stats`、统一模式与块克隆状态字段及 `Volume.volumeUsedBytes`），并纳入 `crates/cli/tests/contract.rs` 持续校验。
- [x] **Windows CI 自动化验证工作流**：落地 [.github/workflows/ci.yml](../.github/workflows/ci.yml)，覆盖 `cargo fmt`、`cargo check --locked`、默认与 `fault-injection` 双特性 `clippy -D warnings`、Tier 1 全量单元测试/安全/卷恢复/故障注入/契约回归、Tier 2 ReFS 硬件 `#[ignore]` 审计清单及 Release 构建。
- [x] **统一测试专用故障注入框架**：新增 `crates/core/src/fault.rs`（9 类故障模型 + 线程局部 RAII `FaultGuard`），严格隔离在 `fault-injection` 特性中，默认与 Release 构建零编译暴露。
- [x] **工作空间安全删除保护、协作式租约与受限 Git 清理**：补齐未保存 detached HEAD 拦截（`UNSAVED_COMMITS`）、未知忽略文件与受管缓存敏感文件拦截（`UNKNOWN_IGNORED_FILES`）、`workspace lease acquire|release|list` 与 `workspace prune-git --dry-run|--yes`，禁止静默全局 prune。
- [x] **受管卷持久化操作日志、异常恢复与双侧容量预检**：落地 `volume::journal`、`volume::recovery`（`yugfs volume recover`）与 `volume::capacity`，将 ReFS 卷内与宿主 NTFS 双侧阈值及 VHDX 膨胀监控接入 `doctor`、`volume create`、`workspace create`、`baseline create` 与 `baseline apply`。
- [x] **Baseline 内容完整性校验、只读保护与 BuildFacts 事实模型增强**：发布时计算流式 SHA-256 树内容摘要并设置 `FILE_ATTRIBUTE_READONLY`，新增 `baseline info --verify` 与读取/派生前防篡改复核（`BASELINE_TAMPERED`）；引入 `FactProvenance`、`CacheRootSemantics` 与分技术栈 `ReuseTier` 模型。
- [x] **核心大模块单一职责拆分**：将 `workspace/lifecycle.rs` 拆分为 9 个子模块、将 `workspace/baseline.rs` 拆分为 10 个子模块，消除单文件过长导致的维护与审查负担。

### P0 · M4 上层集成与正式交付收尾（待开发）

- [ ] **上层集成示例与适配层**：补充 YuG-Git（调用 `yugfs-core` Rust 库或版本化 CLI）与 YuG-Loop / Coding Agent 工作流的端到端集成示例与最佳实践文档。
- [ ] **包发布元数据定稿**：确认最终 Crate 包名、开源/内部许可证（`LICENSE`）、最低支持 Rust 版本（MSRV）及 Release 二进制打包与版本校验流程。

---

## 3. 独立后续里程碑：Standard 模式与 ReFS 解耦（NTFS 支持）

> 架构设计文档：[docs/design/storage-capability-decoupling.md](design/storage-capability-decoupling.md)

当前 `init` 与 `workspace *` 仍假设管理根位于支持块克隆的 ReFS 卷。后续将以独立里程碑推进以下能力，避免破坏既有同卷 ReFS 安全边界：

- [ ] **存储能力分层解耦**：区分“通用工作空间管理能力（Git Worktree 生命周期、安全删除、Lease、Profiles 识别）”与“块克隆加速能力（`lightweight` 模式与不可变 ReFS 块克隆 Baseline）”。
- [ ] **NTFS 等常规卷上的 `standard` 模式支持**：允许无 ReFS/Dev Drive 环境的开发者在 NTFS 分区直接使用 `yugfs init`、`workspace create --mode standard`、`workspace list/info/remove/recover/lease/prune-git` 及显式 `--mode cached-copy`；当用户请求 `--mode lightweight` 或 ReFS 块克隆时，仍明确返回 `CLONE_UNSUPPORTED`（退出码 `4`），绝不静默降级。
- [ ] **跨卷/混合卷诊断引导升级**：在 `doctor` 与 CLI 提示中清晰区分“可运行 `standard` 模式”与“具备 ReFS 块克隆加速能力”，并覆盖 NTFS + ReFS 双环境自动化回归。

---

## 4. 技术栈与运维体验后续规划

### P1 · 技术栈支持扩展与兼容性增强

- [ ] **NSH 真实完整流程深化验证**：在真实 NSH 项目上验证 `node scripts/nsh.mjs build` 与 `package` 链路，核实多扩展目录与 `.nsh` 可写子集的长期复用边界。
- [ ] **真实大型 npm / pnpm 项目深度验证**：补充带原生二进制模块（`node-gyp`）、`postinstall` 生命周期脚本、跨分支依赖变更、符号链接与其他 pnpm linker 模式的实测。
- [ ] **Yarn 与前端框架缓存评估**：实测 Yarn（Classic / Berry / PnP）及 Vite / Next.js / Angular 开发预构建缓存的隔离性与路径绑定问题，决定是否开放显式可选继承。
- [ ] **跨提交缓存复用策略深化**：在现有 `BuildFacts` 事实来源与分栈 `ReuseTier` 基础上，评估 `PartialAfterDepChange` 场景在真实项目中的可验证条件。
- [ ] **子模块与真实联网 Git LFS 场景**：补齐复杂嵌套子模块与真实 LFS 远端/离线混合场景的提示与边界处理。

### P1 · 受管卷运维体验增强

- [ ] **显式安全卸载命令评估**：评估是否提供受控的 `yugfs volume unmount <id>`（复用“刷新 → 锁卷 → 卸载 → 移除入口 → 释放句柄 → 分离”安全序列，禁止强制分离），降低手动执行 `Optimize-VHD` 的操作门槛。
- [ ] **物理 Dev Drive / 已有 ReFS 卷引导**：在 `doctor` 与文档中进一步优化物理分区 Dev Drive 的推荐检测与引导（避免动态 VHDX 空间膨胀）。

### P2 · 跨技术栈（P2）与多平台演进

- [ ] **P2 技术栈缓存策略按需验证**：对 Maven（`target`）、Gradle（`build` / `.gradle` / daemon 锁）、Python（`.venv` 绝对路径与解释器绑定）、CMake（`CMakeCache` 路径绑定）、Go（本地产物与全局 `GOMODCACHE`）开展专项验证，验证通过后再开放可选继承。
- [ ] **跨平台存储后端抽象（Linux Reflink / macOS APFS）**：当前仅保留模块边界；后续若扩展至 Linux（Btrfs / XFS `FICLONE`）或 macOS（APFS `clonefile`），抽取平台无关存储 trait 并实现对应后端。
- [ ] **并发批量与内存参数调优**：针对超大仓库（数万文件 / 数十 GiB）复核复制线程分批粒度、缓冲区大小与扫描阶段峰值内存，按实测瓶颈决定是否优化。

---

## 5. 待补充验证与需用户显式授权的专项实验清单

以下测试涉及真实系统磁盘变更、管理员权限建卷/卸载或极端故障注入，**在常规开发与 CI（NTFS Runner）中不自动运行**，需在获得明确授权并在隔离实验环境执行：

| 类别 | 待补验证 / 专项实验项 | 是否需显式授权 | 说明与现状 |
|---|---|---|---|
| **受管卷全生命周期（Tier 2）** | 大容量动态 VHDX 真实建卷、挂载、`volume recover` 真实中断复现、安全卸载与 `Optimize-VHD` 离线压缩验证 | **是（涉及磁盘镜像与管理员操作）** | 对应 `volume::tests::remount` 等 `#[ignore]` 硬件测试；本轮已通过 `VolumeOps` + 故障注入完成全阶段状态机验证，真机大容量建卷/卸载未在生产受管卷上执行 |
| **ReFS 硬件回归（Tier 2）** | 本机受管 ReFS 卷上复跑全部 12 项 `#[ignore]` 测试（`refs.rs` 5 项、`workspace.rs` 5 项、`security.rs` 1 项、`remount` 1 项） | **视环境授权（涉及受管卷写入与临时卷）** | GitHub Actions `windows-latest` 为 NTFS，仅列清单不以 mock 替代 |
| **系统与权限环境** | 真实操作系统重启后的开机自动挂载与重挂流程、独立标准用户（非管理员登录会话）端到端验证 | **是（涉及重启与多账户）** | 当前已用受限令牌验证非管理员访问，尚缺独立标准用户登录会话与真实重启回归 |
| **系统与 ReFS 版本覆盖** | Windows 11 24H2 / 25H2 及不同 ReFS 版本实测 | 否（待测试机条件） | 当前主要真机验证环境为 Windows 11 Build 22631 |
| **极端故障与持久性** | 真实断电恢复、磁盘彻底写满期间并发写入记录耐久性、两块可写 ReFS 卷在线互换 | **是（高风险实验环境）** | 现有验证覆盖进程强杀与 9 类故障注入，不宣称断电级事务保证 |
| **长周期运行与初始化中断** | 多轮工作空间/基线轮换下的 ReFS 卷内空间回收率与 VHDX 增长曲线、首次 `init` 中断恢复专项复测 | 否（隔离测试卷可做） | 用于校准 `doctor` 空间预警与膨胀比阈值 |
