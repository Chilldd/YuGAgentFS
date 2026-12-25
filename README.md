# YuG-Agents-FS

面向 Coding Agent 和本地开发者的轻量化工作空间引擎。Git 检出源码，操作系统提供写时复制，构建工具判断缓存有效性。引擎管理工作卷、独立副本、缓存继承与生命周期。

**当前进度 · 2026-12-25**　已完成 M1 存储与工作卷、M2 工作空间与完整 Project Profiles、M3 工作空间生命周期/恢复与不可变 Baseline、以及稀疏文件、Cargo 树内闭环多硬链接 CoW 拆分与 pnpm 依赖树恢复。仅用于可信、可丢弃的本地项目。详细选型结论、官方 Cargo / `huacnlee/cargo` 实测对照与完整 CLI 速查见 [使用指南与实测结论](docs/usage-and-benchmarks.md)；历史记录见 [M2 验证记录](docs/work-logs/m2-workspace.md)和 [M1 存储与卷验收](docs/work-logs/m1-final.md)。

## 创建工作空间

在支持块克隆的 ReFS 卷内，从有提交的普通 Git 主仓或关联工作树运行。需要 PATH 中的 Git。已有使用相同路径的登记时沿用原管理根，首次创建默认在卷入口下初始化 `.yug`。需要自定义位置时，先在项目中执行 `yugfs init --root R:\AgentSpaces`，指定同卷尚不存在的目录。

```powershell
yugfs workspace create --dry-run --json
yugfs workspace create
yugfs workspace create --name login --from dev --new-branch feature/login
yugfs workspace create --branch feature/existing --path R:\Agents\login
```

默认检出 HEAD 对应的提交，使用 detached HEAD，不带入未提交修改。显式目标的父目录须存在。预览不保留名称或路径，执行会重新分配并核对。Rust 使用 `workspace::init`、`Engine::plan_workspace(&options)` 和 `Engine::create_workspace(&options)`，参数类型为 `yugfs_core::workspace::Options`。

默认 Standard 只检出源码。先从预览的 projects 获取任务 ID，或显式信任[项目配置](docs/project-profiles.md)。以下以单一 Cargo 根项目为例。只有确认来源可信、整个读取期已停写、工具链和构建参数兼容时才可使用 `--source-stable`。

```powershell
yugfs workspace create --mode lightweight --task cargo --source . --source-stable --dry-run --json
```

继承要求同一仓库、同一提交、来源工作树干净，缓存通常应已被 Git 忽略。支持重复指定 `--task`。显式读写用 `--mode cached-copy`。Auto 没有整簇时允许放弃可选缓存，另加 `--allow-copy` 可整批复制。遇安全冲突、来源变化或执行错误直接失败。对于受控的 Cargo 构建目录（含 `--target-dir`）与 NSH `target`，引擎会自动验证树内闭环的多硬链接产物（如 `.exe`/`.rlib`/`build-script-build.exe`）并在目标侧按写时复制拆分为各自独立的单链接文件；指向缓存树外部的硬链接、其他缓存及独立 `yugfs clone` 仍严格拒绝多硬链接。

创建后查看 nextActions，kind 为 command 时提供建议命令，manual 时请根据 reason 核实。继承 node_modules 后仍需确认依赖完整性。预检禁用外部 clean/process 过滤器，转换过的文件可能被保守判为有修改，不检查子模块内部未提交内容。正式检出仍使用本机 Git 过滤器，仅对可信仓库和配置运行。

CLI 可用 Ctrl+C 或 Ctrl+Break 请求取消，库通过 Options.cancel 和 Options.progress 控制取消和接收缓存进度。失败时检查 data.workspace 下的 directoryCreated、workspaceCreated、sourceReady 和 cacheComplete，以及 transfers 各项的 plan.published。工作树、分支和已发布缓存可能保留，重试前先核对 Git 登记及 data.failure 中的清理结果。

## 工作空间与基线管理

除创建外，CLI 提供完整的工作空间生命周期、异常恢复与不可变缓存基线管理（全部命令均支持 `--json` 与 `--dry-run`）：

```powershell
# 工作空间查询、安全移除（默认保护未提交修改）与异常恢复
yugfs workspace list [--repo 路径] [--all] --json
yugfs workspace info <workspace-id|名称> [--repo 路径] [--all] --json
yugfs workspace remove <workspace-id|名称> [--force] [--delete-branch] [--dry-run] --json
yugfs workspace recover [目标] [--repo 路径] [--all] [--force] [--dry-run] --json

# 不可变 Baseline 发布、查询、清理与恢复
yugfs baseline create --task cargo --source . --source-stable --mode lightweight [--trust-config] [--dry-run] --json
yugfs baseline list [--repo 路径] [--all] --json
yugfs baseline info <baseline-id|名称> [--repo 路径] [--all] --json
yugfs baseline remove <baseline-id|名称> [--dry-run] --json
yugfs baseline prune [--keep N] [--dry-run] --json
yugfs baseline recover [目标] [--repo 路径] [--all] [--dry-run] --json

# 从已发布的 Baseline 创建工作空间（自动持读锁、校验树签名与 BuildFacts 兼容性）
yugfs workspace create --mode lightweight --task cargo --baseline <baseline-id> --trust-config --json
```

支持完整 `.yug-workspace.toml`（需显式 `--trust-config` 授权）：包括 `[workspace].profiles/tasks`、`[storage]`、`[baseline]`、`[exclude].paths`（glob 排除）、`[[task]]` 级 `exclude` / `compatibility` / `activity`（含 `.cargo-lock` 活跃构建锁探测）以及 Cargo 自定义 `--target-dir`。P2 技术栈（Maven、Gradle、Python、CMake、Go）提供自动发现与建议命令，默认不开启缓存继承。pnpm 依赖树默认建议原生安装，在受信任配置显式声明 `inherit = ["node_modules"]` 时启用受控内部目录 Junction 重建及 `.modules.yaml` / `.pnpm-workspace-state-v1.json` 路径修正。

## 使用

在 Windows 上使用官方 Rust 工具链。当前验证版本为 1.96.0。常规测试只在临时目录操作，磁盘专项默认跳过。

```powershell
cargo test --workspace --locked
cargo build --release --locked
.\target\release\yugfs.exe doctor --json
.\target\release\yugfs.exe volume list --json
.\target\release\yugfs.exe clone .\crates .\preview --mode auto --dry-run --json
```

目标父目录必须已经存在，目标本身必须不存在。默认 Clone 要求非空数据至少有一个可克隆整簇。CloneOnly 拒绝任何文件数据读写，Copy 显式复制，Auto 只在预检确认能力限制时切换。源须保持稳定。支持普通稀疏文件（保留源稀疏属性与孔洞）；拒绝额外数据流、显式或受保护的 DACL、多硬链接、未知重解析点（默认拒绝符号链接与 Junction）和压缩/加密/完整性流等不支持的属性。

Rust 调用方只需引用 `crates/core` 下的 `yugfs-core`。

```rust
use yugfs_core::{Engine, CloneMode, Result};

fn preview() -> Result<()> {
    let engine = Engine::builder().threads(4).build()?;
    let request = engine.clone_path("crates", "preview").mode(CloneMode::Auto);
    let plan = request.plan()?;
    println!("{:?}", plan.planned);
    // 确认写入范围后，request.run()? 会重新预检。
    Ok(())
}
```

工作卷通过 `volume create <宿主目录> --size 52GiB` 显式新建。该命令需要管理员权限，会初始化、分区并格式化本次新建的动态镜像。仅在获授权的隔离目录执行。容量参数 GB 和 GiB 均按 2³⁰ B 解释。挂载入口为宿主下的 `yugfs.volume`，该名称保留给受管卷。登记目录默认为 `%LOCALAPPDATA%\YuG-Agents-FS`，可通过进程环境变量 `YUGFS_HOME` 指定独立目录，后续查询及使用须沿用同一登记目录。用 `volume info <ID>` 查询，`volume mount <ID>` 恢复挂载。错误时先检查阶段与残留，不要重新格式化或直接分离。

## 团队日常运维指南

1. **权限边界**：仅 `volume create` 和系统重启后的 `volume mount` 需要管理员权限；受管卷挂载完成后，日常 `doctor`、`volume list/info`、`clone`、`init`、`workspace *` 与 `baseline *` 均可在普通（非管理员）用户终端正常运行。
2. **重启后恢复**：Windows 重启后动态 VHDX 默认处于未挂载状态。先运行 `yugfs doctor` 或 `yugfs volume list` 确认卷 ID，再由管理员执行 `yugfs volume mount <volume-id>` 恢复目录入口（不会重新格式化，原有项目与基线数据完好保留）。
3. **动态 VHDX 空间监测与压缩**：删除工作空间或基线后，ReFS 卷内空间可立即复用，但宿主 VHDX 文件大小不会自动缩小。定期运行 `yugfs doctor` 或 `yugfs volume info <volume-id>` 核对 `hostAllocatedBytes` 与 `hostFreeBytes`；当宿主分配明显膨胀且确认无任何进程占用该卷后，先安全卸载再使用管理员 PowerShell 的 `Optimize-VHD -Path <storage.vhdx> -Mode Full` 回收宿主空间，切勿在挂载中强行压缩或直接删除镜像文件。
4. **中断与故障恢复**：若传输或创建中途被 `Ctrl+C` / 进程异常中断，先运行 `yugfs workspace recover --dry-run` 与 `yugfs baseline recover --dry-run` 确认残留范围，再去掉 `--dry-run` 执行安全清理；已处于 `Ready` 状态、持锁中或含未提交修改的工作空间默认受到保护，不会被自动删除。

构建目录随 `CARGO_TARGET_DIR` 改变。测试镜像与构建输出应分开，避免清理构建目录时删除镜像。

## 开发从这里开始

1. 阅读 [M1 开发交接与验收清单](docs/m1-handoff.md)，确认首版范围、开发顺序和安全边界。
2. 按 [Storage Engine 详细设计](docs/design/storage-engine.md)和 [Volume Manager 详细设计](docs/design/volume-manager.md)实现，CLI 与库共用策略。
3. 用 [总体设计](docs/workspace-engine-design-and-validation.md)核对模块关系，用[验证计划](docs/validation-plan.md)区分已测样本和待验证的产品行为。

后续阶段再接入 Baseline 和工作空间恢复。实验的入口、适用环境和复跑限制见[实验说明](benchmarks/README.md)。原始 PoC 及磁盘实验不能作为产品实现或常规测试直接运行。
