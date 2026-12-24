# Windows ReFS Lightweight Worktree 可行性技术验证报告

- **验证日期**：2026-12-24
- **目标项目**：YuG-Git（`D:\WorkSpace\YuG\nsh\yug-git`，固定测试 Commit：`af51d362a49303d2afeee24e391f9751043af26d`）
- **最终结论**：**有条件推荐集成**（在 ReFS / Dev Drive 卷上采用「原生 `git worktree add` + Rust 直接调用 Win32 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 块克隆白名单构建目录」方案，非 ReFS 卷自动明确提示并回退到标准 Worktree）

---

## 1. 环境信息

### 1.1 硬件与操作系统

| 项目 | 实测值 |
|---|---|
| 操作系统 | Microsoft Windows 11 家庭版 23H2 (`10.0.22631`, Build `22631`, 64 位) |
| CPU | Intel Core i5-14400F (10C / 16T) |
| 内存 | 15.83 GB（实验前空闲 3.16 GB） |
| 宿主物理卷 | `C:` (NTFS, 400 GB, 4 KB 簇, 剩余 142.90 GB)；`D:` (NTFS, 540.70 GB, 4 KB 簇, 剩余 392.47 GB) |
| 现有 ReFS / Dev Drive | 无（`C:` 与 `D:` 的 `FILE_SUPPORTS_BLOCK_REFCOUNTING` 均为 `False`） |
| 实验新建 Dev Drive | `R:`（动态扩展 100 GB VHDX：`D:\Temp\refs-poc-devdrive.vhdx`） |
| ReFS 版本与簇大小 | ReFS `3.10`，AllocationUnitSize = `4096` 字节（4 KB），`CHECKSUM_TYPE_NONE` |
| 块克隆能力标志 | `GetVolumeInformationW` 返回 `Flags=0x5FC436CF`，`FILE_SUPPORTS_BLOCK_REFCOUNTING = True` |

### 1.2 工具链版本

| 工具 | 版本 / 路径 |
|---|---|
| PowerShell | `7.6.3` |
| Git | `git version 2.55.0.windows.3` |
| Rustc / Cargo（项目工具链） | `rustc 1.97.0` / `cargo 1.97.0 (c980f4866 2026-06-30)`（`rustup which cargo`） |
| PATH 默认 Cargo | `cargo 1.102.0` (`huacnlee/cargo 0.103.0-5`，带全局构建缓存，已与官方 Cargo 严格区分测试） |
| Node.js / npm | `v24.18.0` / `11.16.0` |
| NSH CLI | `nsh 0.10.0 (138a434)`（位于项目 `.nsh/toolchain/nsh/bin/nsh.exe`） |
| Robocopy `/NOCLONE` | **不支持**（Build 22631 传入 `/NOCLONE` 报错退出码 `16`：`无效参数 #7:“/NOCLONE”`） |
| sccache | 已安装（`C:\Users\EDY\.cargo\bin\sccache.exe`） |

### 1.3 YuG-Git 项目现状规模（只读采集）

原始仓库 `D:\WorkSpace\YuG\nsh\yug-git` 总计 **44,667 个文件、38,664.97 MB（~37.76 GiB）**：

| 目录 | 文件数 | 逻辑大小 (MB) | 说明 |
|---|---:|---:|---|
| `target/` | 26,452 | 22,564.40 | 根目录构建产物 |
| `.nsh/` | 12,376 | 12,482.34 | NSH 工具链与构建缓存 |
| `ext/` | 5,240 | 3,592.20 | 含 `ext/yug-git-native/target` 构建产物 |
| `native/` | 148 | 18.36 | Rust 核心库源码 |
| `.git/` | 243 | 5.04 | Git 仓库元数据 |
| `src/` + `assets/` + 其余 | 208 | 2.63 | 前端源码与资源 |

可见源码与 `.git` 不足 25 MB，**99.9% 以上空间均为构建产物与工具链缓存**。

---

## 2. 实验方法

1. **隔离与安全**：在 `D:\Temp\refs-poc-devdrive.vhdx` 创建 100 GB 动态扩展 VHDX，通过 `BusType=File Backed Virtual`、`PartitionStyle=RAW` 与 `Location` 严格校验后格式化为 `R:` ReFS Dev Drive。所有实验在 `R:\refs-poc\` 下独立执行，全程未改动原始 YuG-Git 仓库。
2. **原生 Block Cloning 工具**：使用零外部依赖的 Rust 程序 `R:\refs-poc\tools\refs-clone\src\main.rs` 直接调用 Win32 `DeviceIoControl(FSCTL_DUPLICATE_EXTENTS_TO_FILE)`，显式处理 4 KB Cluster Size 对齐、非对齐 EOF 向上取整、1 GiB 分块、空文件、Reparse Point 跳过、时间属性保留，并严格区分 `cloned_files`、`empty_files`、`fallback_files`、`failed_files`，绝不静默降级。
3. **空间测量原则**：不以目录属性大小衡量物理占用，而是静置等待 ReFS 后台刷盘后采集 `Get-Volume -DriveLetter R` 的 `SizeRemaining` 变化，并单独记录宿主 `D:\Temp\refs-poc-devdrive.vhdx` 文件大小变化。
4. **可重复资产**：
   - Rust 块克隆工具：`R:\refs-poc\tools\refs-clone\src\main.rs`
   - 阶段 2 脚本与数据：`R:\refs-poc\scripts\phase2-block-clone.ps1`、`R:\refs-poc\results\phase2.json`
   - 阶段 3 脚本与数据：`R:\refs-poc\scripts\phase3-cow-isolation.ps1`、`R:\refs-poc\results\phase3.json`
   - 阶段 4 脚本与数据：`R:\refs-poc\scripts\phase4-git-worktree.ps1`、`R:\refs-poc\results\phase4.json`
   - 阶段 5 脚本与数据：`R:\refs-poc\scripts\phase5-official-cargo.ps1`、`R:\refs-poc\results\phase5-official-cargo.json`（及 `huacnlee/cargo` 对照 `phase5.json`）
   - 阶段 6 脚本与数据：`R:\refs-poc\scripts\phase6-agent-sim.ps1`、`R:\refs-poc\results\phase6.json`

---

## 3. 基础文件复制性能（阶段 2）

测试数据集（`R:\refs-poc\base`）：**2,028 个文件、逻辑大小 1,544.85 MB**（含 1 GiB 随机大文件、2,000 个 128 B~16 KB 小文件、20 个 10~40 MB 二进制文件、以及 0 B / 1 B / 4095 B / 4096 B / 4097 B / 123,456 B / 5 MB+777 B 边界文件）。每组重复 3 次取中位数：

| 复制方式 | 耗时中位数 (ms) | R: 卷空间增量中位数 (MB) | VHDX 增量中位数 (MB) | 克隆成功 / 空文件 / 回退 | 说明 |
|---|---:|---:|---:|---|---|
| Robocopy 默认 (`/E /R:0 /W:0 /XJ`) | 2,385.56 | +1,551.03 | +1,472.00 | 未块克隆（全量物理写入） | Windows 11 23H2 Robocopy 默认不触发 ReFS 块克隆 |
| Robocopy `/NOCLONE` | N/A | N/A | N/A | 失败（退出码 16） | Build 22631 不支持 `/NOCLONE` 参数 |
| Robocopy `/MT:8` | 1,982.56 | +1,551.67 | +960.00 | 未块克隆（全量物理写入） | 多线程仅提速 17%，依然全量占用物理磁盘 |
| Win32 Block Cloning API（1 线程） | 539.26 | ≈ 0（稳态 -2.75*） | +128.00 | 2,027 / 1 / 0 | 速度为 Robocopy 默认的 **4.4x**，零回退 |
| Win32 Block Cloning API（8 线程） | **208.60** | ≈ 0（稳态 -2.64*） | +96.00 | **2,027 / 1 / 0** | 速度为 Robocopy 默认的 **11.4x**，100% SHA256 校验通过 |

> *注：Run 间删除旧目录触发 ReFS 异步垃圾回收导致单次波动；随后对 `refs-clone` 启用 `FSCTL_SET_SPARSE(1) -> SetEndOfFile -> FSCTL_DUPLICATE_EXTENTS_TO_FILE -> FSCTL_SET_SPARSE(0)` 优化后，连续创建 **3 份 1.54 GB 克隆（总逻辑 4.63 GB / 6,084 文件）**，每份耗时 **202~233 ms**，**即时物理增量仅 +40.11 MB（3 秒后 +40.12 MB，零临时预留尖峰）**，单份净元数据占用仅 **13.37 MB（逻辑大小的 0.86%，节省 99.14% 空间）**。

**缓存与宿主 VHDX 说明**：
- Run 1 到 Run 2/3 因操作系统文件系统元数据缓存变热，Robocopy 从 3,142 ms 降至 2,262 ms；API 克隆受磁盘读缓存影响极小（仅操作元数据）。
- 动态 VHDX 文件在 ReFS 删除内部文件后**不会自动收缩**，且 ReFS COW 元数据日志会按 VHDX 块粒度推高宿主 `.vhdx` 体积；生产中若使用 VHDX 需区分卷内可用空间与宿主 `.vhdx` 体积。

---

## 4. Copy-on-Write 正确性（阶段 3）

基于 110 MB Base（含 100 MB 随机大文件、10 MB 截断测试文件及源码/配置文件）克隆出 `agent-a`、`agent-b`、`agent-c` 三个工作空间：

| 验证项 | 实测结果 | 证据 |
|---|---|---|
| Agent A 局部改写 16 字节 + 改源码 + 新增文件 | **通过** | `agent-a` SHA256 变化，Base / B / C 的 SHA256 100% 未变，新文件仅存于 A |
| Agent B 全量覆盖 100 MB 文件 | **通过** | 触发真实写时复制，R: 空间净增 `+93.60 MB`（含截断 10 MB 释放），Base / C 未受影响 |
| Agent B 重命名 / 截断（10 MB -> 128 KB） / 原子替换 | **通过** | Base / A 的原文件名、10 MB 长度与 SHA256 全部保持原样 |
| Agent C 删除文件 | **通过** | Base / A / B 对应文件完好可读 |
| Base 修改文件 | **通过** | A / B / C 已克隆副本 SHA256 仍为 v1，无硬链接式污染 |
| 3 个 Agent 并发写入（各写 50 文件 + 修改共享起源文件） | **通过** | 三方互不串写，内容完全隔离 |
| 彻底删除 Base 后读取克隆目录 | **通过** | A / B / C 所有未删文件（含 100 MB / 10 MB 块克隆文件）可读且 SHA256 完全一致 |

---

## 5. Git Worktree 兼容性（阶段 4）

在独立克隆的 YuG-Git 仓库（含 200 MB 被 `.gitignore` 忽略的 `target/` 产物）上测试：

1. **相同 Commit 场景**：
   - `git worktree add --no-checkout --detach`（21.75 ms）+ `refs-clone --exclude .git`（199.21 ms，353 文件全量克隆成功）+ `git read-tree HEAD`（22.67 ms），总计 **245.09 ms**。
   - `.git` 指针文件完整保留，`git status` 干净，`git diff` 为空，且成功继承被 `.gitignore` 忽略的 `target/` 产物。
   - `git status` / `diff` / `add` / `commit` / `branch` / `switch` / `worktree list` / `worktree remove` 全部通过，HEAD、Index、工作目录完全独立。
   - **细节发现**：`git read-tree HEAD` 不填充索引 stat-cache，首次 `git status` 耗时 `117.97 ms`（刷新 stat cache），第二次降至 `21.17 ms`。
2. **关键边界场景实测结果**：
   - **不同目标 Commit / 分支**：若 Base 在 `c2` 而目标 Worktree 指向 `c1`，直接全目录克隆 + `read-tree HEAD` 会导致工作目录保留 `c2` 文件内容（`M file.txt`）以及 `c2` 新增文件残留为未跟踪（`?? only_in_c2.txt`）；即使执行 `git reset --hard HEAD`，`only_in_c2.txt` 仍残留为 untracked。
   - **Base 存在未提交修改/未跟踪文件**：全目录块克隆会把脏文件一并复制到新 Worktree，污染隔离性。
   - **Junction / 符号链接**：`refs-clone` 通过 `FILE_ATTRIBUTE_REPARSE_POINT` 跳过 Junction（实测 `skipped_reparse = 1`），避免了目录循环与误克隆目标目录。
   - **结论**：**不应将「全目录块克隆 + `read-tree`」直接用于跨分支/跨 Commit 场景**。工程上更优的方案是：**标准 `git worktree add` 检出目标 Commit 的受控源码 + 仅对白名单构建/依赖目录（`target/`、`ext/*/target/`、`.nsh/`、`node_modules/` 等）执行 ReFS 块克隆**。

---

## 6. 真实项目构建性能（阶段 5）

构建目标：`cargo build --locked --manifest-path ext/yug-git-native/Cargo.toml`（使用项目 `rust-toolchain.toml` 指定的官方 `cargo 1.97.0`，共 156 个 crate，构建后 `target/` 逻辑大小 `1,647.40 MB` / `2,099` 文件；同时记录了 `huacnlee/cargo` 环境差异）。

| 实验组 | 创建耗时 | 创建磁盘增量 | 首次构建耗时 | 重编 crate 数 | 构建磁盘增量 | 增量构建耗时 | 峰值系统内存 |
|---|---:|---:|---:|---:|---:|---:|---:|
| **A. Base** | — | — | 60.02 s | 156 / 156 | +1,799.37 MB | 无修改 1.19 s (0 crate) | 14.87 GB |
| **B. Standard Worktree**（不继承） | 135.02 ms | +18.52 MB | **60.70 s** | **156 / 156** | **+1,963.27 MB** | 1.20 s (2 crates) | **14.99 GB** |
| **C. Normal Copy**（Robocopy 全量复制含 target） | 7,177.14 ms | +1,432.50 MB | 8.49 s | 2 / 156 | +260.63 MB（总 +1,693.13 MB） | — | 12.97 GB |
| **D. Lightweight Worktree**（ReFS 块克隆继承） | **595.92 ms** | **+38.97 MB** | **8.51 s** | **2 / 156** | **+324.33 MB（总 +363.30 MB）** | **1.26 s** (2 crates，无修改 1.20 s) | **13.06 GB** |

### 核心机制分析

1. **路径变化对 Cargo 缓存的真实影响**：
   - 在 Cargo 1.97 中，**154 / 156（98.7%）个第三方 crates.io 依赖全部命中缓存、零重新编译**！因为它们的源码位于全局 `%USERPROFILE%\.cargo\registry\src\`，绝对路径与编译参数均未变化。
   - 仅工作区内的 **2 个本地 path crate**（`yug-git-core` 和 `yug-git-native`）因绝对路径变化触发重编，仅耗时 **8.51 s**（相比 Standard Worktree 的 `60.70 s` **提速 7.1 倍，缩短 86.0% 构建时间**）。
2. **磁盘增量对比**：
   - Lightweight Worktree「创建 + 首次构建」总物理增量仅 **+363.30 MB**，相比 Standard Worktree 的 **+1,981.79 MB** 节省 **81.7%** 磁盘空间，相比 Normal Copy 的 **+1,693.13 MB** 节省 **78.5%**。
3. **关于 `huacnlee/cargo` 与 `sccache`**：
   - 若用户本机使用官方 Cargo，ReFS 块克隆继承 `target/` 已能直接省去 98.7% 的依赖重编；若希望跨分支/升级依赖后也能复用编译产物，可叠加 `sccache` 作为编译级补充（两者互补，不冲突）。
4. **目录分层建议**：
   - **适合全局共享（无需克隆）**：`%USERPROFILE%\.cargo\registry`、`%USERPROFILE%\.cargo\git`、`sccache` 缓存目录、只读 NSH 工具链（`.nsh/toolchain`）。
   - **适合 ReFS 块克隆继承**：各 crate 的 `target/`、`ext/*/target/`、项目内可写 `.nsh/` 缓存、`node_modules/`（如引入）。
   - **必须严格独立（禁止共享/克隆）**：`.git` 指针文件与 worktree 独立 Index/HEAD、进程锁文件（如 `.cargo-lock`）。

---

## 7. 并行工作空间资源消耗与多 Agent 模拟（阶段 5 并行 + 阶段 6）

### 7.1 多 Lightweight Worktree 并行构建（阶段 5）

- 创建 3 个 Lightweight Worktree（各含 1.65 GB 逻辑 `target/`）：单工作空间耗时 `411 ~ 639 ms`，**3 个合计初始磁盘增量仅 `+127.50 MB`**（承载 4.95 GB 逻辑数据）。
- **2 并发构建**：总墙钟时间 `12.58 s`（各编 2 crate），磁盘增量 `+668.68 MB`，峰值内存 `13.63 GB`，无锁竞争。
- **3 并发构建**：总墙钟时间 `9.97 s`（p1 `2.51 s`、p2 `2.90 s`、p3 首次 `8.92 s`），磁盘增量 `+521.93 MB`，峰值内存 `13.40 GB`，无锁竞争、无产物污染。
- **3 工作空间总磁盘增量**：创建 + 全部构建合计约 **`1,318 MB`（1.29 GB）**；而 3 个 Standard Worktree 仅冷构建即需 **`~5,945 MB`（5.81 GB）**，**节省约 4.52 GB（77.8%）**，且避免了冷构建 156 crate 并发导致的 16 GB 内存耗尽风险。

### 7.2 3 个独立 Agent 全流程并发模拟（阶段 6）

模拟 `Agent A`（修改 `yug-git-native`）、`Agent B`（修改 `yug-git-core`）、`Agent C`（先引入语法错误导致构建失败 `exit=101`，再自动修复重编 `exit=0`）三个独立进程并发执行：

| 验证指标 | 实测结果 |
|---|---|
| 3 个 Agent 工作空间创建总耗时 / 磁盘增量 | `1,284.65 ms` / `+146.75 MB` |
| 3 Agent 并发修改 + 构建（含 C 失败恢复）+ 提交总耗时 | **`12.34 s`**（A: 11.67s, B: 11.55s, C: 11.77s） |
| 3 工作空间峰值磁盘增量 | `+1,173.85 MB` |
| 文件修改隔离 & Git 提交隔离 | **全部通过**（3 个独立分支与独立 Commit，Base 保持干净） |
| Agent C 编译失败恢复 | **通过**（失败 `exit=101` 不影响 A/B，修复后 `exit=0` 并提交成功） |
| 异常退出清理（`worktree remove --force` + `prune`） | **通过** |
| 删除 Agent A 后 Agent B / C 继续构建 | **通过**（B `0.16 s`、C `0.12 s` 均构建通过） |
| 删除全部 3 个工作空间后空间释放 | 释放 **`1,169.78 MB`**，净残留仅 `4.07 MB`（**99.65% 回收**） |

---

## 8. 已发现的问题及限制

1. **Windows 版本与 Robocopy 限制**：Windows 11 23H2（Build 22631）的 `robocopy` **既不支持 `/NOCLONE`，默认也不触发 ReFS 块克隆**。依赖 Robocopy 会在大量存量 Windows 11 机器上静默退化为全量物理复制。
2. **仅限同一 ReFS 卷内生效**：ReFS Block Cloning 要求源与目标必须在**同一个 ReFS / Dev Drive 卷**，不支持跨卷，不支持 NTFS。大多数开发者默认磁盘仍是 NTFS，需要引导或提供创建 Dev Drive 的前置条件。
3. **`SetEndOfFile` 临时预留空间尖峰**：直接 `SetEndOfFile` + `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 会让 ReFS 临时预留逻辑大小空间再异步释放；必须在目标句柄上先设置 `FSCTL_SET_SPARSE(true)` -> `SetEndOfFile` -> `FSCTL_DUPLICATE_EXTENTS_TO_FILE` -> `FSCTL_SET_SPARSE(false)` 才能彻底消除尖峰。
4. **跨 Commit / 脏 Base 不可整目录块克隆源码**：全目录块克隆 + `read-tree HEAD` 仅适用于干净 Base 且相同 Commit 的特例；通用集成必须采用「Git 检出源码 + ReFS 块克隆白名单缓存目录」。
5. **动态 VHDX 宿主空间不自动收缩**：若用户使用 VHDX Dev Drive，删除 Worktree 后 ReFS 卷内空间会立即/数秒内回收（实测 99.65%），但宿主 `.vhdx` 文件体积不会自动变小，长期使用需定期 `Optimize-VHD` / `diskpart compact vdisk`。
6. **未覆盖项说明**：本次受 15.83 GB 内存与完整 NSH 打包体量限制，阶段 5/6 以 YuG-Git 的重型 Rust 扩展 `ext/yug-git-native`（156 crates, 1.65 GB target）作为真实构建基准，未执行完整 38 GB 根目录 `nsh package` 3 并发压测；NSH 自身 `.nsh/` 缓存是否包含绝对路径硬编码，建议在正式集成前针对 `node scripts/nsh.mjs build` 补测一次单工作空间迁移验证。

---

## 9. 汇总对比表与 YuG-Git 集成建议

### 9.1 Standard Worktree vs Lightweight Worktree 实测汇总表

（基于 `ext/yug-git-native` 官方 Cargo 1.97 真实构建，156 crates，单份 `target/` 逻辑大小 1,647.40 MB）

| 指标 | Standard Worktree | Lightweight Worktree | 差异 |
|---|---|---|---|
| 创建耗时 | 135.02 ms | 595.92 ms | +460.90 ms（多克隆 2,419 个构建文件） |
| 初始磁盘增量 | +18.52 MB | +38.97 MB | +20.45 MB（换取 1.65 GB 逻辑构建缓存） |
| 首次构建耗时 | 60.70 s (156 crates) | **8.51 s** (2 crates) | **-52.19 s（快 7.1 倍 / -86.0%）** |
| 增量构建耗时 | 1.20 s (2 crates) | 1.26 s (2 crates) | 基本持平（+0.06 s） |
| 构建后磁盘增量（创建+首次构建） | +1,981.79 MB | **+363.30 MB** | **-1,618.49 MB（节省 81.7%）** |
| 三工作空间总磁盘增量 | ~5,945 MB（3×1,982 MB） | **~1,174 ~ 1,318 MB** | **节省 ~4.5 ~ 4.6 GB（约 78%）** |
| 并行构建稳定性 | 3 并发冷构建易撞 16 GB 内存墙 | 2/3 并发全部通过，零锁竞争，峰值 13.4 GB | 稳定性与资源裕度显著更优 |
| 文件隔离正确性 | 100% 隔离 | 100% 隔离（COW 写时复制全部校验通过） | 一致 |

### 9.2 最终技术判断

1. **ReFS 能否作为 YuG-Git 的轻量化存储基础？** **能。** 实测 ReFS 3.10（4 KB 簇 Dev Drive）块克隆成功率 100%、COW 隔离零污染、空间回收率 99.65%。
2. **是否值得与 Git Worktree 结合？** **非常值得。** 但最佳实践是「原生 `git worktree add` 管源码 + ReFS 块克隆管白名单构建产物目录（`target/`、`ext/*/target/`、`node_modules/` 等）」，兼顾跨分支正确性与缓存继承。
3. **是否能够减少构建耗时，还是仅能减少磁盘占用？** **两者都能显著改善！** 在官方 Cargo 1.97 下，不仅节省 ~78%~82% 磁盘空间，还因为 98.7%（154/156）第三方依赖命中缓存，首次构建耗时从 60.70 s 直降至 8.51 s（**快 7.1 倍**），并大幅降低并发构建内存峰值。
4. **Robocopy 是否足以满足初版需求？** **不足以。** 实测 Windows 11 23H2（Build 22631）的 Robocopy 不支持 `/NOCLONE` 且默认不块克隆，会静默退化为全量物理复制，不可作为跨版本依赖。
5. **是否需要 Rust 直接调用 Windows Block Cloning API？** **需要，且实现成本极低。** 本次 PoC 用约 300 行零外部依赖的 Rust 代码即完整实现了多线程 `FSCTL_DUPLICATE_EXTENTS_TO_FILE` 块克隆、稀疏预分配防尖峰优化与精确失败统计，性能达 Robocopy 的 11.4 倍，非常契合 YuG-Git 的 Rust 核心库架构（可直接合入 `yug-git-core`）。
6. **是否适合作为 YuG-Git 的正式功能？** **适合作为 ReFS / Dev Drive 环境的增强加速能力正式集成。**
7. **实现成本、兼容性风险和后续维护成本**：
   - **实现成本低**：`yug-git-core` 内置 ~300 行 Win32 FFI 模块 + Worktree 创建器增加卷能力检测（`FILE_SUPPORTS_BLOCK_REFCOUNTING`）与白名单目录克隆即可落地。
   - **兼容性风险可控**：仅需处理 NTFS 降级提示（明确告知未启用块克隆，不静默伪造）、跨卷检测、Reparse Point 跳过以及稀疏预分配防尖峰。
   - **维护成本低**：依赖稳定的 Win32 公开 IOCTL 契约，不依赖外部 CLI 行为差异。

### 9.3 最终结论

**有条件推荐集成。**

**集成前提与落地路线**：
1. 在 `yug-git-core` 中直接以 Rust Win32 API（`FSCTL_DUPLICATE_EXTENTS_TO_FILE` + 临时 `FSCTL_SET_SPARSE` 优化）实现块克隆，**不依赖 Robocopy**。
2. 采用 **「标准 `git worktree add` + 白名单产物目录 ReFS 块克隆」** 模式，天然兼容不同分支/Commit、脏 Base 与 Git 过滤器。
3. 创建 Worktree 前自动调用 `GetVolumeInformationW` 检测 `FILE_SUPPORTS_BLOCK_REFCOUNTING`：满足条件时启用 Lightweight Worktree；若仓库位于 NTFS，则明确提示用户迁移或挂载 Dev Drive，并回退到标准 Worktree（或可与 `sccache` 组合使用）。
