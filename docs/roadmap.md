# 待开发清单与路线图

> 更新时间：2026-12-25<br>
> 当前里程碑进度：**M0（实验验证）✓ → M1（存储与受管卷）✓ → M2（工作空间与 Profiles）✓ → M3（不可变 Baseline 与生命周期恢复）✓ → M4（安全加固、正式契约与工程质量完善）✓ → 通用 COW 架构重构（Phase 1–5：技术栈无关 Lightweight 默认、Snapshot Engine、统一 Statistics、Volume Compact 预检与旧架构精简）✓ → 下一步：P0 稀疏 VHDX 在线自动回收 & M5 Standard 模式与 ReFS 解耦**

---

## P0 · 最高优先级 · 稀疏 VHDX 在线自动回收（待开发）

- [ ] **让受管 ReFS 工作卷在保持读写挂载时，自动将已释放的空间归还宿主磁盘。** 本项在所有未完成任务中排第一，优先于 M4 其他收尾项和 M5。独立实验已验证可行性，正式 Volume Manager 尚未支持。

### 为什么优先处理

删除工作空间后，ReFS 可用空间已经恢复，普通动态 VHDX 在宿主盘上仍多占 15.34 GiB。现有工作卷执行一次在线 ReTrim 后仍占 18.13 GiB，实际回收 0 字节。仅看卷内剩余容量会漏掉宿主盘持续增长的问题。M3 已支持克隆卷内的稀疏文件，本项处理的是承载整个卷的 VHDX 文件。

本机 Windows 11、NTFS 宿主、ReFS 测试卷连续三轮各写入并删除 768 MiB。稀疏镜像无需常驻进程或主动维护，三轮都在删除后第 10～20 秒之间观察到宿主实际分配量下降，分别减少约 741、720、720 MiB。普通镜像即使每轮执行 ReTrim，分配量仍从 452 MiB 增至 2980 MiB。上述时间和回收量是本机观测值，不作为跨机器承诺。详见[专项实验报告](experiments/online-reclaim.md)和[逐轮数据](../benchmarks/results/trim-summary.csv)。

### 实现范围

- [ ] **新卷创建与挂载。** 验证宿主文件系统和系统版本的稀疏镜像支持，记录实际卷模式。统一建卷、重新打开、手动挂载、开机自动挂载、容量探测和异常恢复的打开参数。现有挂载及克隆预检会报 `0xC03A001A`，实验通过 `OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS` 打开成功。保留卷身份、路径和权限校验。
- [ ] **自然回收与容量诊断。** 优先依靠系统回收，不在每次删除工作空间或 Baseline 后执行全卷 ReTrim。`doctor` 分开显示卷内使用量、镜像文件长度、宿主实际分配量和宿主剩余空间。用实际分配量的前后差评估回收，不能把文件长度或 ReTrim 处理范围算作收益。
- [ ] **维护与旧卷兼容。** 评估自然回收不足时的空闲维护。主动 ReTrim 曾使卷内可用量短时骤降，并观察到约 177 ms 的写入落盘延迟。维护前后复测容量，保留既有低空间保护。普通动态卷继续可用，禁止自动修改已有镜像属性。旧卷迁移另行设计备份、停写、校验和回退流程。

### 验收条件

- [ ] 用正式 CLI 在独立普通卷和稀疏卷复测。至少三轮写入、删除和延迟采样，记录删除前后及第 10、20、30 秒的宿主实际分配量，确认未卸载、未主动 ReTrim 时也能重复回收。保留对照数据，解释未回收部分。
- [ ] 验证仍被其他工作空间引用的共享块保持可读，最后一个引用删除后可回收。并发构建和读写期间核对文件哈希、构建输出、延迟与容量告警，重挂和系统重启后复核数据及自动挂载。
- [ ] 在隔离环境验证多日轮换、异常中断恢复、宿主空间不足及不支持稀疏镜像时的行为。通过兼容性和可靠性验证后，再决定新建卷是否默认启用。

---

## 1. 里程碑总览

| 里程碑 | 核心目标 | 当前状态 | 关键记录 |
|---|---|---|---|
| **M0** | ReFS 可行性验证、缓存因果对照、API 审查与原生卷实验 | 已完成（已归档） | [archive/README.md](archive/README.md) |
| **M1** | 独立 Storage Engine、Windows 原生 Volume Manager、`yugfs` 基础 CLI | 已完成 | [m1-acceptance.md](work-logs/m1-acceptance.md) · [m1-final.md](work-logs/m1-final.md) |
| **M2** | 原生 Git Worktree、`init`、Project Profiles 自动识别与受控缓存继承 | 已完成 | [m2-workspace.md](work-logs/m2-workspace.md) |
| **M3** | 工作空间生命周期与异常恢复、不可变 Baseline、完整 `.yug-workspace.toml`、稀疏文件、pnpm 联接恢复、Cargo 树内硬链接 CoW 拆分、跨权限锁、`doctor` 诊断、开机自动挂载与外部 Worktree `baseline apply` | 已完成 | [m3-baseline-and-hardening.md](work-logs/m3-baseline-and-hardening.md) |
| **M4** | 安全加固与工程质量完善（安全删除与 Lease、受限 Git 清理、Volume Operation Journal 与恢复、双侧容量预检、Baseline 内容完整性、核心模块拆分、统一故障注入、正式 JSON Schema v1 与 Windows CI） | 已完成 | [m4-security-hardening.md](work-logs/m4-security-hardening.md) |
| **通用 COW 重构与稳定性加固** | 技术栈无关通用 Storage/Workspace Engine、默认 Lightweight 切换、Snapshot Engine 与共享 `immutable/`、统一 Statistics（含跨卷分簇换算）、`volume compact-preflight`、外部 Apply 冲突保护、统一递归过滤、来源协作 Lease 与递归指纹、故障注入与真机验收 | 已完成（原生 .NET 7/8 SDK 待对应环境补测） | [architecture-decision.md](experiments/architecture-decision.md) · [statistics-and-performance.md](design/statistics-and-performance.md) · [migration.md](guides/migration.md) |
| **M5** | **Standard 模式与 ReFS 解耦（NTFS 支持）**：让纯 Git Worktree 的 `standard` 模式可在普通 NTFS 等常规卷运行，仅 `lightweight` 块克隆路径强依赖 ReFS | **设计已完成，待排期实现** | [storage-capability-decoupling.md](design/storage-capability-decoupling.md) |

---

## 2. M4 进展与剩余交付清单

### P0 · M4 安全加固与工程质量完善（已完成）

- [x] **正式 JSON Schema 契约文件与自动化回归**：产出 Draft 2020-12 正式契约 [schemas/yugfs-cli-v1.schema.json](../schemas/yugfs-cli-v1.schema.json) 与 [schemas/README.md](../schemas/README.md)，覆盖全部 23 个子命令及成功/失败/取消/预览载荷，并纳入 `crates/cli/tests/contract.rs` 持续校验。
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
