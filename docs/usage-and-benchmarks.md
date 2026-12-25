# YuG-Agents-FS 使用指南与实测结论

> 适用版本：当前 `master` · Windows 11 + ReFS（受管动态 VHDX 目录挂载或本地 Dev Drive）  
> 测试环境：Windows 11（Build 22631）、官方 Rust/Cargo 1.96.0、`huacnlee/cargo` 1.102.0（0.103.0-5）、Git 2.55.0、Git LFS 3.7.1、Node 24.18.0、.NET SDK 11.0.100；受管隔离 ReFS 卷（4 KiB 簇）。

本文汇总 **不同技术栈与两种 Cargo 的最佳实践选型**、**隔离 ReFS 卷实测数据**、**完整 CLI 用法速查** 以及 **团队日常运维边界**。

---

## 1. 核心选型结论（先看这张表）

| 你的开发场景 | 推荐 `yugfs` 模式 | 原因与实测效果 |
|---|---|---|
| **纯 Rust 项目 + 本机默认 `huacnlee/cargo`** | `yugfs workspace create`（默认 **`standard`**） | `huacnlee/cargo` 自身将中间产物和第三方依赖缓存在 `$CARGO_HOME/targets/`，本地 `target/` 仅放最终 `.exe`/`.pdb`。实测 43 crate 项目新工作空间首次构建 **134 ms（50/50 全部 Fresh）**，双工作空间**真并发**改码编译 **1.5–2.9 s** 且产物路径各自独立、互不覆盖。无需额外建 Baseline。 |
| **官方 Cargo / NSH / 指定本地 `--target-dir` 的 Rust 项目** | `baseline create --mode lightweight` + `workspace create --baseline <id>` | 产物全部写入项目本地 `target/`（含多硬链接 `.exe`/`.rlib`/`build-script-build.exe`）。`yugfs` 自动校验树内闭环硬链接并按 ReFS CoW 拆分为独立单链接副本。实测 43 crate 项目冷编 **36.3 s** → Baseline 捕获 **0.73 s（99.85% 块克隆共享）** → 新工作空间创建 **0.53 s** → 首次构建 **10.6 s（41/43 Fresh）** → 改码重编 **1.4 s（42/43 Fresh）**。 |
| **Node / npm 项目（含锁文件）** | 可选 `lightweight` / `baseline` 继承 `node_modules` | 要求受控普通 `package-lock.json`；默认排除 `.vite`、`.cache`，继承后按提示核实依赖完整性。 |
| **pnpm 工作区项目** | 默认建议 `standard` + 原生 `pnpm install`；固定离线场景可在受信任配置显式开启 `inherit = ["node_modules"]` | 显式开启后自动捕获并重建内部及跨子包目录 Junction（支持通过 Baseline 封存与延迟重建），同时自动修正 `.modules.yaml`（`virtualStoreDir`）和 `.pnpm-workspace-state-v1.json`（`projects`）路径并校验零源路径残留。 |
| **.NET 项目（`.csproj` / `.sln` / `.slnx`）** | `standard` + 原生 `dotnet restore` / `dotnet build` | 依赖原生 NuGet 全局缓存，避免 `bin/`、`obj/` 绝对路径残留；实测双工作空间并发改码独立构建通过且主仓零污染。 |
| **P2 技术栈（Maven / Gradle / Python / CMake / Go）** | `standard` | 自动发现项目并给出建议命令，默认关闭缓存继承。 |

---

## 2. 实测数据汇总

以下全部为本机隔离 ReFS 测试镜像（`bc0c-18f43a2edfa0ccc4-1`，4 KiB 簇）上的自动化真实运行数据，独立隔离环境变量，测完均已安全分离镜像。

### 2.1 官方 Cargo vs `huacnlee/cargo` 同项目对照（43 crate 真实项目）

样本：离线完整克隆本仓库（`yugfs-core` + `yugfs`，共 43 个 crate），Release 构建（`--release --offline --locked`）。

| 对比维度 | 官方 Cargo 1.96.0 + `yugfs` Baseline (`lightweight`) | `huacnlee/cargo` 1.102.0 + `yugfs` (`standard`) |
|---|---|---|
| 主仓冷构建耗时 | **36,328 ms**（编译 43 crates） | **33,891 ms**（构建 50 单元） |
| 产物目录分布 | 本地 `target/`：**247.9 MB**（427 文件，含 **34 项多硬链接**） | 本地 `target/`：**4.97 MB**（6 文件，最终 `.exe`/`.pdb`）；全局 `CARGO_HOME/targets/`：**231.6 MB**（853 文件） |
| Baseline 捕获 | **726 ms**，块克隆 **247.5 / 247.9 MB（99.85%）**，基线内 0 多硬链接 | 无需 Baseline |
| 创建新工作空间 | **531 ms**（检出源码 + 轻量继承 `target/`） | 直接 `git worktree add` |
| 新工作空间首次构建（未改码） | **10,572 ms**（**41 Fresh**，2 个本地 crate 因路径迁移重编） | **134 ms**（**50 Fresh，0 重编**） |
| 改 1 行 CLI 源码后重编 | **1,415 ms**（**42 Fresh**，仅重编 1 个 crate） | **双工作空间真并发**：`ws1` **2,888 ms**、`ws2` **1,535 ms**（均 **49 Fresh，1 重编**） |
| 并发隔离表现 | 每个工作空间独立 `target/`，物理与锁 100% 隔离 | 双工作空间**同时**执行 `cargo build --release` 均退出 0，最终 `.exe` 分别生成在各自工作空间下的 `target/release/`，无锁报错、无产物互覆盖 |

**补充说明（`huacnlee/cargo` 使用注意点）**：
1. 如果工具链绕过 `PATH` 直接调用官方 `cargo`（如 NSH 的 `node scripts/nsh.mjs build`），`huacnlee/cargo` 不会生效，此时应使用 `yugfs` 的 Baseline + `lightweight` 继承本地 `target/`（M0 实测 NSH 冷编 65.3 s → 轻量继承 7.3 s）。
2. 在小项目（`fork-small`，含 `build.rs` 与 `rerun-if-changed`）上实测：`huacnlee/cargo` 在两个工作空间并发分别改为 `CORE_FORK_A` 和 `CORE_FORK_B` 后同时构建（595 ms / 453 ms），各自输出 `CORE_FORK_A:BUILD_FORK_A` 和 `CORE_FORK_B:BUILD_FORK_B`，产物路径独立。
3. 本机 `huacnlee/cargo 1.102` 搭配 `rustc 1.96` 跑测试/Clippy 时会额外输出一条无害的 `warning[E0602]: unknown lint: dead_code_pub_in_binary`；需要严格 `-D warnings` 检查时可切回官方 Cargo（`rustup which cargo`）。

### 2.2 Cargo 多硬链接与 `build.rs` / `cargo clean` 隔离实测

样本：含 `corelib` + `demo_app` + `build.rs`（`cargo:rerun-if-changed=version.txt`）的本地工作区（`cold_debug = 768 ms`，`cold_release = 493 ms`，`target/` 共 148 文件，含 **22 项真实多硬链接**）：
- `baseline create --mode lightweight --task cargo` 自动验证树内闭环并按 CoW 拆分为独立单链接副本（基线内 `multi_hardlinks = 0`）。
- 继承后的 `ws-a` 二次无修改构建 **0 重编**；修改 Rust 源码与 `version.txt` 后，debug 与 release 顶层 `.exe` 均正确刷新，而 `ws-b` 与主仓输出保持不变。
- `ws-a` 执行 `cargo clean` 删除其 `target/` 后，`ws-b`、Baseline 和主仓 100% 完好且可继续运行和构建。

### 2.3 大规模目录树、稳定性与安全边界实测

| 验证项 | 实测结果 |
|---|---|
| **5,000 文件目录树**（混合小文件与 4 KiB 整簇） | `baseline create` **1,767 ms**（扫描 **194 ms**，计划内存 `planBytes` **1.20 MiB**）；`workspace create --baseline` **1,618 ms** |
| **稀疏文件（ReFS 实盘）** | 0 B、对齐多空洞、非对齐尾部数据、非对齐尾部空洞全部保留 `FILE_ATTRIBUTE_SPARSE_FILE` 与空洞布局，精确分离 `sparseHoleBytes`，删源后哈希一致 |
| **pnpm 联接与元数据修正** | 支持工作树直传与 Baseline 封存两条链路，重建内部 `.pnpm` 与跨子包 `apps/ui` 目录 Junction，修正 `.modules.yaml` / `.pnpm-workspace-state-v1.json` 且验证零源路径残留 |
| **复杂 Git（离线 LFS 过滤器 + 本地子模块）** | `--dry-run` 零触发外部 clean/smudge 过滤器；检出不自动拉取子模块；`workspace remove` 干净删除且不伤子模块源仓 |
| **运行中中断与恢复** | 对 5,000 文件传输中的 `yugfs workspace create` 进程组发送 `CTRL_BREAK_EVENT`，退出码 130、JSON 完整，`workspace recover` 彻底清理残留 |
| **受限（非管理员）令牌** | 已挂载受管 ReFS 卷上：`volume info`、`doctor`、8192 B ReFS 块克隆、日常 `workspace *` / `baseline *` 全部正常；`volume create` / `volume mount` 严格返回 `ACCESS_DENIED` |
| **删除与防篡改边界** | 跨项目嵌套工作空间、同名重建、路径互换、子目录外链、篡改 Baseline 插入硬链接、活跃 `.cargo-lock`（含 `target/debug/.cargo-lock`）全部准确拦截 |

---

## 3. 完整 CLI 用法速查

所有命令均支持 `--json`（stdout 仅输出单个版本化 JSON 对象，进度与诊断输出到 stderr）；写入类命令均支持 `--dry-run` 只读预览。

### 3.1 环境诊断与受管工作卷

```powershell
# 环境与运维诊断（当前卷块克隆能力、权限、Git 版本、已登记受管卷状态与空间告警）
yugfs doctor
yugfs doctor --json
yugfs doctor <源路径> <目标路径> --json

# 管理员创建动态 ReFS 工作卷（挂载到 <宿主目录>\yugfs.volume，无需独立盘符）
yugfs volume create D:\YuG-Workspaces --size 100GB --json

# 查看所有受管卷与本机可用 ReFS 卷
yugfs volume list --json
yugfs volume info <volume-id> --json

# 系统重启后由管理员恢复挂载（仅核验身份并重挂，绝不重新格式化）
yugfs volume mount <volume-id> --json
```

### 3.2 独立文件/目录克隆

```powershell
# 预览与执行（默认 clone；支持 --mode clone|clone-only|copy|auto、--threads N）
yugfs clone R:\Base R:\Copy --dry-run --json
yugfs clone R:\Base R:\Copy --mode clone --threads 8 --json
```

### 3.3 工作空间全生命周期

```powershell
# 可选：显式指定同卷管理根（首次 workspace create 默认自动初始化卷入口下的 .yug）
yugfs init --root D:\YuG-Workspaces\yugfs.volume\.yug --dry-run --json
yugfs init --root D:\YuG-Workspaces\yugfs.volume\.yug --json

# 创建工作空间（默认 Standard 仅检出源码，detached HEAD，不带入未提交修改）
yugfs workspace create --dry-run --json
yugfs workspace create --name feat-login --from main --new-branch feat/login --json
yugfs workspace create --branch feat/existing --path D:\YuG-Workspaces\yugfs.volume\agents\a1

# 从受管 Baseline 轻量继承缓存（自动持共享读锁、核验树签名与 BuildFacts 兼容性）
yugfs workspace create --name agent-1 --mode lightweight --task cargo --baseline <baseline-id> --json

# 直接从已停写、干净的工作树继承缓存（需显式确认 --source-stable）
yugfs workspace create --mode auto --task cargo --source . --source-stable --trust-config --json

# 查看列表、详情、安全移除（默认保护未提交修改）与异常恢复
yugfs workspace list [--all] --json
yugfs workspace info <workspace-id|名称> --json
yugfs workspace remove <workspace-id|名称> [--delete-branch] [--force] [--dry-run] --json
yugfs workspace recover [目标] [--all] [--force] [--dry-run] --json
```

### 3.4 不可变 Baseline 管理

```powershell
# 从已验证且停写的来源发布不可变 Baseline（支持 --mode lightweight|cached-copy|auto）
yugfs baseline create --name release-v1 --mode lightweight --task cargo --source . --source-stable [--trust-config] --dry-run --json
yugfs baseline create --name release-v1 --mode lightweight --task cargo --source . --source-stable [--trust-config] --json

# 查看、恢复残缺基线、按保留数清理旧基线、删除指定基线（有活跃读锁时自动拒绝删除）
yugfs baseline list [--all] --json
yugfs baseline info <baseline-id|名称> --json
yugfs baseline recover [目标] [--all] [--dry-run] --json
yugfs baseline prune --keep 2 [--dry-run] --json
yugfs baseline remove <baseline-id|名称> [--dry-run] --json
```

### 3.5 `.yug-workspace.toml` 完整配置示例

项目根目录可放置 `.yug-workspace.toml`（须显式传 `--trust-config` 才会生效，CLI 显式参数优先于配置，敏感路径 `.git`/`.env*`/密钥等永远硬拒绝不可被配置覆盖）：

```toml
version = 1

[workspace]
profiles = ["rust", "nodejs", "dotnet"]
tasks = ["rust-custom", "web"]

[storage]
mode = "auto"
fallback = ["standard"]
allow_data_copy = false

[baseline]
selection = "explicit"
version = "release-v1"

[exclude]
paths = ["**/logs/**", "**/.vite/**"]

[[task]]
id = "rust-custom"
root = "."
command = ["cargo", "build", "--release", "--target-dir", "custom-target"]
inherit = ["custom-target"]
required = true
exclude = ["**/tmp/**"]
compatibility = ["platform", "lock_graph", "flags"]
activity = ["managed_writer", "cargo_profile_lock"]

[[task]]
id = "web"
root = "frontend"
command = ["pnpm", "install"]
inherit = ["node_modules"]
required = false
```

---

## 4. 团队日常运维与已知边界

1. **权限分工**：仅 `volume create` 与系统重启后的 `volume mount` 需要管理员权限；卷挂载后，普通（非管理员）用户可正常使用全部 `doctor`、`clone`、`workspace *` 与 `baseline *` 命令（跨进程锁已使用跨权限安全文件锁）。
2. **登记目录一致性**：默认登记目录为 `%LOCALAPPDATA%\YuG-Agents-FS`，若通过环境变量 `YUGFS_HOME` 指定了独立目录，后续所有命令须沿用同一 `YUGFS_HOME`。
3. **动态 VHDX 空间监控与手动压缩**：
   - 删除工作空间/基线后，ReFS 卷内空间立即可复用，但宿主 `storage.vhdx` 长度不会自动缩小。
   - 定期执行 `yugfs doctor` 检查告警（宿主剩余 < 10 GiB 或 VHDX 分配显著膨胀时会提示）。
   - 确需回收宿主空间时：先确认卷内无任何活跃进程与工作空间操作，安全卸载后再由管理员运行 `Optimize-VHD -Path <storage.vhdx> -Mode Full`，切勿在挂载中强行压缩或直接删除镜像。
4. **已知边界**：
   - 同卷约束：MVP 要求主仓、Baseline、临时区与所有 Worktree 位于同一支持块克隆的 ReFS 卷（工具全局缓存如 `~/.cargo`、NuGet 全局包不受此限制）。
   - 多硬链接边界：仅受控的 Cargo 构建目录与 NSH `target` 允许树内闭环多硬链接 CoW 拆分；树外硬链接、其他缓存及独立 `yugfs clone` 保持拒绝。
   - 异常恢复：遇到 `Ctrl+C` 或进程崩溃后，先用 `workspace recover --dry-run` 与 `baseline recover --dry-run` 预览确认，再执行清理；损坏记录存在时会自动暂停孤立临时清理以防误删。
