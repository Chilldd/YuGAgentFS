# 待开发清单与路线图

> 更新时间：2026-12-25  
> 当前里程碑进度：**M0（实验验证）✓ → M1（存储与受管卷）✓ → M2（工作空间与 Profiles）✓ → M3（不可变 Baseline、生命周期恢复与生产加固）✓ → M4（上层集成与生态扩展，进行中）**

---

## 1. 里程碑总览

| 里程碑 | 核心目标 | 当前状态 | 关键记录 |
|---|---|---|---|
| **M0** | ReFS 可行性验证、缓存因果对照、API 审查与原生卷实验 | 已完成（已归档） | [archive/README.md](archive/README.md) |
| **M1** | 独立 Storage Engine、Windows 原生 Volume Manager、`yugfs` 基础 CLI | 已完成 | [m1-acceptance.md](work-logs/m1-acceptance.md) · [m1-final.md](work-logs/m1-final.md) |
| **M2** | 原生 Git Worktree、`init`、Project Profiles 自动识别与受控缓存继承 | 已完成 | [m2-workspace.md](work-logs/m2-workspace.md) |
| **M3** | 工作空间生命周期与异常恢复、不可变 Baseline、完整 `.yug-workspace.toml`、稀疏文件、pnpm 联接恢复、Cargo 树内硬链接 CoW 拆分、跨权限锁与 `doctor` 诊断 | 已完成 | [m3-baseline-and-hardening.md](work-logs/m3-baseline-and-hardening.md) |
| **M4** | 上层集成（YuG-Git / YuG-Loop）、契约正式化、跨技术栈深化与运维体验完善 | **待开发** | 见下文清单 |

---

## 2. 待开发功能清单

### P0 · M4 上层集成与正式交付准备

- [ ] **正式 JSON Schema 契约文件**：为当前现行 CLI（`schemaVersion: 1`，覆盖 18 个子命令的成功/失败/取消/预览输出）产出正式的机器可校验 JSON Schema（替代已归档的 M0 草案 `docs/archive/experiments/result.schema.json`），并纳入自动化契约回归测试。
- [ ] **上层集成示例与适配层**：补充 YuG-Git（调用 `yugfs-core` Rust 库或版本化 CLI）与 YuG-Loop / Coding Agent 工作流的端到端集成示例与最佳实践文档。
- [ ] **包发布元数据定稿**：确认最终 Crate 包名、开源/内部许可证（`LICENSE`）、最低支持 Rust 版本（MSRV）及 Release 二进制打包与版本校验流程。

### P1 · 技术栈支持扩展与兼容性增强

- [ ] **NSH 真实完整流程深化验证**：在真实 NSH 项目上验证 `node scripts/nsh.mjs build` 与 `package` 链路，核实多扩展目录与 `.nsh` 可写子集的长期复用边界。
- [ ] **真实大型 npm / pnpm 项目深度验证**：补充带原生二进制模块（`node-gyp`）、`postinstall` 生命周期脚本、跨分支依赖变更、符号链接与其他 pnpm linker 模式的实测。
- [ ] **Yarn 与前端框架缓存评估**：实测 Yarn（Classic / Berry / PnP）及 Vite / Next.js / Angular 开发预构建缓存的隔离性与路径绑定问题，决定是否开放显式可选继承。
- [ ] **跨提交缓存复用策略深化**：研究并明确跨 Commit 复用同一任务基线时的 `BuildFacts` 细分判定（如锁文件未变但仅修改业务源码时的安全复用策略）。
- [ ] **子模块与真实联网 Git LFS 场景**：补齐复杂嵌套子模块与真实 LFS 远端/离线混合场景的提示与边界处理。

### P1 · 受管卷运维体验增强

- [ ] **卷空间压缩引导或显式安全卸载命令评估**：评估是否提供受控的 `yugfs volume unmount <id>`（复用现有“刷新→锁卷→卸载→移除入口→释放句柄→分离”安全序列，禁止强制分离），降低运维人员手动执行 `Optimize-VHD` 的操作门槛。
- [ ] **物理 Dev Drive / 已有 ReFS 卷引导**：在 `doctor` 与文档中进一步优化物理分区 Dev Drive 的推荐检测与引导（避免动态 VHDX 空间膨胀）。

### P2 · 跨技术栈（P2）与多平台演进

- [ ] **P2 技术栈缓存策略按需验证**：对 Maven（`target`）、Gradle（`build` / `.gradle` / daemon 锁）、Python（`.venv` 绝对路径与解释器绑定）、CMake（`CMakeCache` 路径绑定）、Go（本地产物与全局 `GOMODCACHE`）开展专项验证，验证通过后再开放可选继承。
- [ ] **跨平台存储后端抽象（Linux Reflink / macOS APFS）**：当前仅保留模块边界；后续若扩展至 Linux（Btrfs / XFS `FICLONE`）或 macOS（APFS `clonefile`），抽取平台无关存储 trait 并实现对应后端。
- [ ] **并发批量与内存参数调优**：针对超大仓库（数万文件 / 数十 GiB）复核复制线程分批粒度、缓冲区大小与扫描阶段峰值内存，按实测瓶颈决定是否优化。

---

## 3. 待补充的专项测试与验证

| 类别 | 待补验证项 | 说明 |
|---|---|---|
| **系统与权限环境** | 真实系统重启后重挂流程、独立标准用户（非管理员登录会话）端到端验证 | 当前已用受限令牌验证非管理员访问，尚缺独立普通用户会话与真实重启回归 |
| **系统兼容性** | 更多 Windows 11 版本（如 24H2 / 25H2 及不同 ReFS 版本）实测 | 当前主要验证环境为 Windows 11 Build 22631 |
| **极端故障与持久性** | 真实断电恢复、磁盘彻底写满期间的并发基线/工作空间记录耐久性、两块可写 ReFS 卷在线互换 | 现有验证覆盖进程强杀与部分故障注入，不宣称断电级事务保证 |
| **长周期运行** | 长期多轮工作空间与基线轮换下的 ReFS 卷内空间回收率与 VHDX 增长趋势监测 | 用于完善 `doctor` 空间预警阈值 |
| **初始化中断** | 首次 `init` 或并发创建期间收到 `Ctrl+C` / 强杀的登记完整性专项复测 | 核对登记锁与空目录残留清理 |
