# YuG-Agents-FS

面向 Coding Agent 和本地开发者的轻量化工作空间引擎。Git 检出源码，操作系统提供写时复制，构建工具判断缓存有效性。引擎管理工作卷、独立副本、缓存继承与生命周期。

**当前进度 · 2026-12-24**　M1 已实现 Windows CLI 和 Rust 库，限可信、可丢弃的本地目录。本机 M1 验收通过，包含无盘符 ReFS 卷创建、克隆、失败清理与重挂。见[验收结果与适用边界](docs/work-logs/m1-final.md)及[首轮记录](docs/work-logs/m1-acceptance.md)。

## 使用

在 Windows 上使用官方 Rust 工具链。当前验证版本为 1.96.0。常规测试只在临时目录操作，磁盘专项默认跳过。

```powershell
cargo test --workspace --locked
cargo build --release --locked
.\target\release\yugfs.exe doctor --json
.\target\release\yugfs.exe volume list --json
.\target\release\yugfs.exe clone .\crates .\preview --mode auto --dry-run --json
```

目标父目录必须已经存在，目标本身必须不存在。默认 Clone 要求非空数据至少有一个可克隆整簇。CloneOnly 拒绝任何文件数据读写，Copy 显式复制，Auto 只在预检确认能力限制时切换。源须保持稳定。拒绝稀疏文件、额外数据流、显式或受保护的 DACL、多硬链接、未知重解析点和不支持的属性。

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

构建目录随 `CARGO_TARGET_DIR` 改变。测试镜像与构建输出应分开，避免清理构建目录时删除镜像。

## 开发从这里开始

1. 阅读 [M1 开发交接与验收清单](docs/m1-handoff.md)，确认首版范围、开发顺序和安全边界。
2. 按 [Storage Engine 详细设计](docs/design/storage-engine.md)和 [Volume Manager 详细设计](docs/design/volume-manager.md)实现，CLI 与库共用策略。
3. 用 [总体设计](docs/workspace-engine-design-and-validation.md)核对模块关系，用[验证计划](docs/validation-plan.md)区分已测样本和待验证的产品行为。

后续阶段再接入 [Project Profiles](docs/project-profiles.md)、Git Worktree、Baseline 和工作空间恢复。实验的入口、适用环境和复跑限制见[实验说明](benchmarks/README.md)。原始 PoC 及磁盘实验不能作为产品实现或常规测试直接运行。
