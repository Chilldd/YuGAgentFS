# M3 开发与真机验证日志 · 2026-12-25

> 对应主要提交：`95a2ca0`、`f6b963d`、`3422423`、`52a1c38`、`303e317`  
> 验证环境：Windows 11（Build 22631）、官方 Rust/Cargo 1.96.0、`huacnlee/cargo` 1.102.0、Git 2.55.0、Git LFS 3.7.1、Node 24.18.0、.NET SDK 11.0.100；受管隔离 ReFS 卷（`bc0c-18f43a2edfa0ccc4-1`，4 KiB 簇）。

---

## 1. 本阶段核心交付

### 1.1 工作空间生命周期与异常恢复（`95a2ca0`、`f6b963d`）
- 新增 `crates/core/src/workspace/lifecycle.rs` 及对应 CLI 命令：`workspace list`、`workspace info`、`workspace remove`、`workspace recover`。
- 实现基于持久化记录的严格归属校验：仅按登记 ID/名称定位目标，核对仓库、Git Worktree 登记、受管父目录、实际卷 GUID 与目录对象 ID；默认保护未提交修改，支持 `--delete-branch`、`--force` 与 `--dry-run`。
- 实现中断/崩溃恢复逻辑，清理未完成工作空间与孤立暂存目录；检测到损坏记录时暂停孤立临时清理，避免误删。
- 修复路径不存在判定、损坏记录定位与 CLI 参数用法提示。

### 1.2 不可变 Baseline、完整配置、稀疏文件与 pnpm 恢复（`3422423`）
- 新增 `crates/core/src/workspace/baseline.rs` 与 `crates/cli/src/baseline_cli.rs`，落地全部 6 个基线命令：`baseline create/list/info/remove/prune/recover`，支持共享读锁、树签名校验与防并发删除。
- 完善 `crates/core/src/workspace/profiles.rs` 及 `build_facts.rs`，支持完整 `.yug-workspace.toml`（`[workspace]`、`[storage]`、`[baseline]`、`[exclude]`、`[[task]]` 级排除/兼容性/活跃探测、自定义 Cargo `--target-dir`）与 P2 技术栈自动发现。
- Storage Engine 新增普通稀疏文件支持（保留 `FILE_ATTRIBUTE_SPARSE_FILE` 与空洞布局，分离 `sparseHoleBytes` 统计）。
- 新增 `crates/core/src/workspace/profiles/pnpm.rs`，在受信配置显式声明 `inherit = ["node_modules"]` 时支持工作树直传与 Baseline 封存两条链路，重建内部与跨子包目录 Junction 并修正 `.modules.yaml` / `.pnpm-workspace-state-v1.json` 路径。

### 1.3 Cargo 树内硬链接 CoW 拆分、跨权限锁与运维诊断（`52a1c38`、`303e317`）
- **解决 M2 遗留兼容性限制**：对受控 Cargo 构建目录（含自定义 `--target-dir`）与 NSH `target`，验证多硬链接全部闭环位于同一缓存树内后，在目标侧按 ReFS CoW 拆分为独立单链接副本；树外硬链接、其他缓存与独立 `yugfs clone` 仍严格拒绝。
- **跨权限文件锁与非管理员日常访问**：改用跨权限安全锁机制，实现“仅 `volume create/mount` 需管理员，日常 `doctor`/`volume list|info`/`clone`/`workspace *`/`baseline *` 普通用户即可运行”。
- **增强 `yugfs doctor`**：一次性输出当前卷能力、权限状态、线程上限、Git 版本、所有已登记受管卷的挂载与空间状态，并在宿主剩余空间偏低或 VHDX 分配膨胀时发出告警。
- 补充真实项目实测对照（官方 Cargo vs `huacnlee/cargo`）与团队运维指引。

---

## 2. 真机验证汇总

详细对照数据已归档至 [实测数据汇总](../archive/benchmarks-summary.md#1-现行产品实测数据2026-12-25)，核心验证项如下：

| 验证场景 | 实测结论 |
|---|---|
| **43 crate 真实项目（官方 Cargo 1.96.0）** | 冷编 36.3 s（`target/` 247.9 MB 含 34 项多硬链接）→ Baseline 捕获 726 ms（99.85% 块克隆、0 多硬链接）→ 派生工作空间 531 ms → 首次构建 10.6 s（41/43 Fresh）→ 改 1 行 CLI 重编 1.4 s（42/43 Fresh） |
| **43 crate 真实项目（`huacnlee/cargo` 1.102.0）** | `standard` 模式新工作空间首次构建 134 ms（50/50 Fresh）；双工作空间真并发改码编译 1.5–2.9 s，各自产物独立无冲突 |
| **`build.rs` 与 `cargo clean` 隔离** | 含 22 项真实多硬链接的本地工作区拆分继承后二次构建 0 重编；改码与改 `version.txt` 仅刷新当前空间；`ws-a` 执行 `cargo clean` 不影响 `ws-b`、Baseline 与主仓 |
| **5,000 文件大规模目录树** | `baseline create` 1,767 ms（扫描 194 ms，计划内存 1.20 MiB）；`workspace create --baseline` 1,618 ms |
| **稀疏文件 ReFS 实盘** | 0 B、对齐多空洞、非对齐尾部数据、非对齐尾部空洞均保留稀疏属性与空洞布局，删源后哈希一致 |
| **pnpm 联接与路径修正** | 直传与 Baseline 两条链路重建内部 `.pnpm` 与跨子包 `apps/ui` 目录 Junction，修正 `.modules.yaml` 与 `.pnpm-workspace-state-v1.json`，零源路径残留 |
| **复杂 Git（离线 LFS + 本地子模块）** | `--dry-run` 零触发外部过滤器；检出不自动拉取子模块；`workspace remove` 不伤子模块源仓 |
| **中断取消与恢复** | 对 5,000 文件传输中进程发送 `CTRL_BREAK_EVENT`，退出码 130、JSON 完整，`workspace recover` 彻底清理残留 |
| **受限令牌与安全防篡改** | 非管理员令牌下挂载后日常操作全部通过，`volume create/mount` 返回 `ACCESS_DENIED`；嵌套空间、同名重建、路径互换、子目录外链、篡改 Baseline、活跃 `.cargo-lock` 全部拦截 |

---

## 3. 遗留项与后续方向

M2 记录中的主要技术限制（Cargo 原生多硬链接拦截、5,000 文件规模测量、离线 LFS 过滤器与运行中中断恢复）均已在本阶段完成闭环。剩余 M4 集成、更多技术栈扩展与长周期系统级专项测试统一转入 [待开发清单与路线图](../roadmap.md) 持续跟踪。
