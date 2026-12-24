# Windows ReFS Lightweight Worktree 补充验证报告

- **验证日期**：2026-12-24
- **验证基础**：沿用已有 ReFS 3.10 Dev Drive（`R:`，4 KB 簇，`D:\Temp\refs-poc-devdrive.vhdx`）与零依赖 Rust Win32 Block Cloning 工具（`R:\refs-poc\tools\refs-clone\target\release\refs-clone.exe`）
- **约束遵守**：未修改 YuG-Git 业务代码与原始仓库（`D:\WorkSpace\YuG\nsh\yug-git` 保持 `master` 干净未动）；保留所有前期及本次原始数据。

---

## 1. 完整 NSH 项目构建缓存继承（实验 1）

### 实验方式
将原始 YuG-Git 项目的 `.nsh`（12.19 GiB / 12,376 文件）、根 `target`（22.07 GiB / 26,466 文件）、`ext/yug-git-native/target`（3.51 GiB / 5,214 文件）与 `native/core/target`（0.02 GiB / 30 文件）完整准备于 `R:\refs-poc\suppl\full-base`，采用生产推荐模式 **「`git worktree add --detach` + 16 线程白名单目录块克隆」** 创建 `R:\refs-poc\suppl\full-lw`，执行真实 `node scripts/nsh.mjs build`。

### 实测结果（原始数据：`suppl1-nsh-full-build.json`）

| 阶段 / 操作 | 耗时 | R: 磁盘增量 | 峰值系统内存 | 构建结果与细节 |
|---|---:|---:|---:|---|
| Base 首次构建（迁至 R: 后） | `12.84 s` | `+0.83 MB` | `13.71 GB` | `exit=0`，`yug-git-native (10.6s)` + `App.tsx (187ms)` |
| Base 无修改二次构建 | `1.20 s` | `+3.49 MB` | `12.99 GB` | `exit=0`，仅 `App.tsx (138ms)` |
| **创建完整 Lightweight Worktree** | **`4.48 s`**（4,481 ms） | **`+436.94 MB`** | — | 4 个白名单目录合计 **37.79 GiB / 44,086 文件全量块克隆成功，0 回退** |
| **LW 首次完整 NSH 构建** | **`8.51 s`** | **`+20.39 MB`** | **`13.59 GB`** | **`exit=0`**，`yug-git-native (7.1s)` + `App.tsx (145ms)` |
| LW 无修改二次构建 | `1.20 s` | `-4.26 MB` | `13.11 GB` | `exit=0`，`App.tsx (135ms)`，与 Base 完全一致 |
| LW 修改 TSX 前端 (`App.tsx`) 增量构建 | **`1.18 s`** | `-0.88 MB` | `13.11 GB` | `exit=0`，跳过 Rust，仅重建 `App.tsx (137ms)` |
| LW 修改 Rust 后端 (`native/core`) 增量构建 | **`7.21 s`** | `+24.70 MB` | `13.39 GB` | `exit=0`，`yug-git-native (5.8s)` + `App.tsx (167ms)` |

### 结论与发现
- **完整 NSH 缓存继承完全可行且极快**：`.nsh/` 与根 `target/` 均**未因工作目录绝对路径变化触发全量缓存失效**；37.79 GiB 完整项目从创建到首次 `nsh build` 通过仅需 **`4.48 s + 8.51 s = 12.99 s`**，总物理增量约 **`457 MB`**（仅为 37.79 GiB 逻辑体积的 **1.18%**）。

---

## 2. 源工作空间正在构建时创建 Worktree（实验 2）

### 实验方式
在独立仓库 `R:\refs-poc\suppl\race\race-base` 启动 60 秒的官方 Cargo 1.97 冷构建（`ext/yug-git-native`），分别在构建第 **6 秒** 和第 **18 秒** 并发执行 Lightweight Worktree 块克隆，同时探测 Cargo 锁文件状态，随后在两个半途克隆出的 Worktree 中执行完整 `cargo build` 验证。

### 实测结果（原始数据：`suppl2-concurrent-build.json`）

| 并发时机 | `target\debug\.cargo-lock` 状态 | 块克隆退出码 | 成功 / 失败文件数 | 精确失败原因（Win32 错误码） | 克隆后 Worktree 构建验证 |
|---|---|---:|---|---|---|
| 构建第 6 秒 (`t6s`) | **`locked_by_cargo`** | `1`（部分失败） | `802` 成功 / **`11` 失败** | `err=2 (ERROR_FILE_NOT_FOUND)`：`rustc` 临时 CGU 文件（`*.rcgu.o`）在扫描与克隆间隙被删 | `exit=0`，耗时 `60.91 s`，重编剩余 `100` crates，无损坏报错 |
| 构建第 18 秒 (`t18s`) | **`locked_by_cargo`** | `1`（部分失败） | `1,527` 成功 / **`2` 失败** | `err=3 (ERROR_PATH_NOT_FOUND)`：`rustc` 临时目录 `rmeta*\full.rmeta` 被删 | `exit=0`，耗时 `40.73 s`，重编剩余 `16` crates，无损坏报错 |

### 结论与风险
- **存在真实并发竞态**：源工作空间正在构建时，`rustc` 频繁创建和删除临时 `.rcgu.o` / `rmeta*` 文件，导致块克隆出现 `ERROR_FILE_NOT_FOUND (2)` / `ERROR_PATH_NOT_FOUND (3)` 报错。
- **Cargo 自身具备较强自愈能力**：由于 Cargo 在 crate 编译完成后才写入 `.fingerprint/`，本次两个半途克隆的 Worktree 均能自动重编未完成 crate 并以 `exit=0` 通过。但对于非原子写入的第三方工具缓存或正在写入 `.fingerprint` 瞬间的竞争，仍存在潜在不一致风险。
- **可落地的防护方案已验证**：Cargo 构建期间会独占锁定 `target\debug\.cargo-lock`，外部非阻塞独占打开检测 **100% 准确识别正在构建**。正式集成时应先检测锁文件：若源正在构建，应等待构建结束、或提示用户并跳过克隆该 `target/`（或从独立“干净基线快照”克隆）。

---

## 3. 跨分支、跨依赖版本、跨构建参数、跨工具链版本的缓存继承（实验 3）

### 实验方式
基于 `native/core`（Rust 1.97，27 crates，基准构建 `13.54 s`），通过「`git worktree add` + ReFS 块克隆旧 `target/`」分别测试 4 类失效边界。

### 实测结果（原始数据：`suppl3-invalidation.json`）

| 场景 | 变更内容 | 构建退出码 | 耗时 | 重编 crate 数 | 旧缓存失效与正确性验证 |
|---|---|---:|---:|---:|---|
| **3a. 跨分支 / 不同 Commit** | 检出 `branch-v2`（新增单元测试）并继承 `v1` 的 `target/` | `0` | `9.32 s` | `1 / 27`（仅 `yug-git-core`） | **通过**：`v2_marker_works` 实测通过，26 个依赖复用，`git status` 干净 |
| **3b. 依赖特性 / `Cargo.lock` 变化** | 给 `serde_json` 增加 `raw_value` feature（触发 `Cargo.lock` 与特性变更） | `0` | `5.03 s` | `2 / 27`（`serde_json` + `yug-git-core`） | **通过**：仅重编受影响子图，其余 25 个依赖复用，无 ABI 错乱 |
| **3c. 构建参数变化** | 设置 `RUSTFLAGS="-C debuginfo=0"` | `0` | `7.14 s` | `27 / 27`（全量安全失效） | **通过**：Cargo 按 `RUSTFLAGS` 哈希隔离并全部重编，未错用旧 `.rlib` |
| **3d. 工具链版本切换** | 从 `rustc 1.97.0` 切换为 `rustc 1.96.0` | `0` | `13.84 s` | `27 / 27`（全量安全失效） | **通过**：Cargo 识别编译器版本变化，旧 1.97 缓存 100% 安全失效重编 |

### 结论
在「Git 检出目标源码 + ReFS 块克隆白名单 `target/`」模式下，Cargo 的指纹失效机制在跨分支、改依赖特性、改 `RUSTFLAGS`、切换 `rustc` 工具链 4 种场景下**全部正确失效，零错误复用或产物污染**。

---

## 4. 块克隆过程中断与失败恢复（实验 4）

### 实测结果（原始数据：`suppl4-fault-recovery.json`）

| 故障场景 | 模拟方法 | 退出码 | 精确 Win32 错误码 / 行为 | 源数据完整性 | 恢复验证 |
|---|---|---:|---|---|---|
| **4a. 进程中途强杀** | 克隆 22 GB `target/` 至 1.5s 时 `Stop-Process -Force` | 被强杀 | 目标目录残留 **`7,142` 个半成品文件** | 源目录 SHA256 100% 完好 | 删除残缺目录后重克隆 `10/10` 成功 |
| **4b. 文件独占锁占用** | `.NET FileStream(..., FileShare.None)` 锁住源文件 | `1` | **`err=32 (ERROR_SHARING_VIOLATION)`**，不静默吞错 | 完好 | 释放锁后重试 `10/10` 成功 |
| **4c. 权限不足** | `icacls /deny` 拒绝当前用户读单个文件 | `1` | **`err=5 (ERROR_ACCESS_DENIED)`**，不静默吞错 | 完好 | 恢复 ACL 后重试 `10/10` 成功 |
| **4d-1. 跨卷块克隆** | `R:` (ReFS) -> `D:` (NTFS) 执行 `--no-fallback` | `1` | **`err=1 (ERROR_INVALID_FUNCTION)`**，`0` 伪造成功 | 完好 | 明确报错，符合「不静默降级」约束 |
| **4d-2. 磁盘空间不足** | 100 GB 卷上非稀疏 `SetEndOfFile(200 GB)` 安全触发内核检查 | 非 0 | **`err=112 (ERROR_DISK_FULL)`**，残留 0 字节空文件 | 完好 | 需在错误路径主动 `remove_file` 清理空文件 |

### 风险与设计要求
1. 进程崩溃/强杀必然在目标位置留下残缺目录（本次实测 7,142 文件），正式实现必须采用 **「克隆到 `.yug-staging-<id>` 临时目录 -> 全部成功后再原子 `rename` 到目标目录」**，并在启动或失败路径自动清理孤立 staging 目录。
2. 遇到 `ERROR_DISK_FULL (112)`、`ERROR_SHARING_VIOLATION (32)`、`ERROR_ACCESS_DENIED (5)` 时必须向上抛出明确错误并清理已创建的 0 字节目标文件，绝不静默伪造为克隆成功。

---

## 5. 完整 38 GB 项目的克隆性能（实验 5）

### 实测结果（原始数据：`suppl5-full-38gb-clone.json`）
测试对象：`R:\refs-poc\suppl\full-base`（排除 `.git` 后共 **44,424 个文件、37.75 GiB 逻辑数据**）。

| 并发线程 | 克隆耗时 | 克隆成功 / 回退 / 失败 | R: 物理增量（元数据开销） | 删除 44,424 文件耗时 | 删除后空间回收 |
|---|---:|---|---:|---:|---:|
| 8 线程 Run 1（冷） | `6,843 ms` | `44,424` / `0` / `0` | `+505.71 MB`（含初始日志扩展） | `2,924 ms` | `287.16 MB` |
| 8 线程 Run 2（热） | `6,389 ms` | `44,424` / `0` / `0` | `+216.69 MB` | `2,773 ms` | `229.75 MB` |
| 8 线程 Run 3（热） | `5,534 ms` | `44,424` / `0` / `0` | `+210.94 MB` | `3,139 ms` | `229.26 MB` |
| **8 线程中位数** | **`6,389 ms`（6.39 s）** | **100% 成功，0 回退** | **`+216.69 MB`（逻辑的 0.56%）** | **`2,924 ms`（2.92 s）** | **~100% 回收** |
| **16 线程** | **`5,249 ms`（5.25 s）** | **100% 成功，0 回退** | **`+159.06 MB`（逻辑的 0.41%）** | — | — |

对比从 D: 传统复制到 R:（`robocopy /MT:16` 耗时 `125.5 s`、占满 `37.75 GiB`），ReFS 块克隆速度提升 **19.6 倍 ~ 23.9 倍**，物理磁盘占用节省 **99.4% 以上**。

---

## 6. 长期使用后的空间及性能变化（实验 6）

### 实验方式
在 `R:\refs-poc\phase5-official\repo-base` 上连续执行 **15 轮**完整生命周期：`创建 Lightweight Worktree (继承 1.65 GB target) -> 唯一源码修改 -> 官方 Cargo 1.97 真实编译 -> 强制删除 + git worktree prune`，逐轮记录耗时、ReFS 卷内空间漂移与宿主 VHDX 文件体积。

### 实测结果（原始数据：`suppl6-long-term-churn.json`）

| 指标 | 前 3 轮均值（Cycle 1~3） | 后 3 轮均值（Cycle 13~15） | 15 轮累计结果 |
|---|---:|---:|---|
| 创建耗时 | `354 ms` | `341 ms` | **无衰减**（波动 `294 ~ 469 ms`） |
| 增量构建耗时 | `8.48 s`（全部 `exit=0`） | `8.54 s`（全部 `exit=0`） | **无衰减**（稳定 `7.24 ~ 10.58 s`） |
| 删除耗时 | `268 ms` | `306 ms` | **稳定**（`253 ~ 365 ms`） |
| **ReFS 卷内空间净漂移（`R:`）** | 每轮删后 2s 约 `+75 MB`（异步 GC 延迟） | 同左 | 结束后静置 6s：**仅 `+0.86 MB`（零泄漏）** |
| **宿主动态 VHDX 文件大小** | 起始 `88,804 MB` | 结束 `89,284 MB` | **单调净增 `+480 MB`（平均 `+32 MB/轮`）** |

### 关键发现与长期运维风险
1. **ReFS 卷内健康度极佳**：15 轮累计逻辑克隆 `24.75 GB` 并真实编译 15 次后，ReFS 卷内空间净漂移仅 `0.86 MB`，且创建/构建/删除性能零退化。
2. **动态 VHDX 单调膨胀风险已被证实**：由于 ReFS 写时复制持续分配新物理簇且动态 VHDX 不会自动回收已释放块，即使 ReFS 卷内剩余空间仍有 `48.99 GB`，宿主 `D:\Temp\refs-poc-devdrive.vhdx` 已膨胀至 **`87.19 GB`**（15 轮高频循环平均每轮增长 `32 MB`）。长期使用动态 VHDX 时，必须配套定期离线压缩（`Optimize-VHD` / `diskpart compact vdisk`），或**强烈推荐用户使用物理磁盘分区 Dev Drive**。

---

## 7. 正式集成建议汇总

综合初版 PoC 与本次 6 项补充验证，给出以下可直接落地的正式集成设计规范：

1. **核心架构（「Git 管源码 + Rust Win32 API 块克隆白名单缓存目录」）**：
   - 使用标准 `git worktree add` 检出目标分支/Commit，彻底避免跨分支残留文件与脏 Base 污染。
   - 在 `yug-git-core` 中直接以 Rust Win32 API 实现多线程（默认 `min(16, cpu)`）`FSCTL_DUPLICATE_EXTENTS_TO_FILE` + `FSCTL_SET_SPARSE(1 -> 0)` 块克隆，白名单覆盖 `.nsh/`、`target/`、`ext/*/target/`、`native/core/target/`、`node_modules/`（可配置）。
   - **不依赖 Robocopy**，确保在 Windows 11 23H2 / 24H2 等所有支持 Dev Drive 的版本上行为一致。
2. **构建中并发保护（必做）**：
   - 克隆 `target/` 前以非阻塞独占方式探测 `target\debug\.cargo-lock`（及对应 profile 锁）；若检测到源正在构建，向 UI 提示并支持「等待构建完成」或「跳过该目录克隆」，避免瞬态 `ERROR_FILE_NOT_FOUND (2)` 竞态。
   - 对 `target/` 内已知瞬态目录（如 `rmeta*`、`*.rcgu.o`）或文件消失错误区分处理，不把真实权限/锁错误静默吞掉。
3. **原子化与故障恢复（必做）**：
   - 每个缓存目录先克隆至同级临时目录（如 `.yug-clone-staging-<uuid>`），全部成功后原子重命名到目标路径；发生 `ERROR_DISK_FULL (112)`、`ERROR_SHARING_VIOLATION (32)`、`ERROR_ACCESS_DENIED (5)` 或进程中断时，清理 staging 目录并在下次启动时扫描清道夫回收孤立 staging 目录。
   - 克隆前预检源/目标卷是否同一卷且 `FILE_SUPPORTS_BLOCK_REFCOUNTING == true`，以及目标卷剩余空间是否满足最低元数据安全阈值（建议 `>= 1 GB`）。
4. **Dev Drive 存储形态建议**：
   - 优先引导用户在**物理分区 Dev Drive** 上存放仓库，从根源消除动态 VHDX 单调膨胀问题；
   - 若用户使用动态 VHDX Dev Drive，在客户端设置/诊断面板中同时展示「卷内可用空间」与「VHDX 宿主占用」，并提供压缩指引。
