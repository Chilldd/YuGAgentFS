# 快速上手指南

本文帮助你在 5 分钟内完成环境准备，无需任何项目配置或提前创建 Baseline，直接派生通用轻量化 COW 工作空间。

---

## 1. 环境要求与诊断

- **操作系统**：Windows 11，支持 ReFS Block Cloning（物理 Dev Drive 或通过 `yugfs volume create` 创建的动态 ReFS 工作卷）。
- **Git**：已安装并在 `PATH` 中可用（Git 仓库派生依赖原生 `git worktree`；普通非 Git 目录无需 Git）。
- **构建工具（仅从源码编译时需要）**：Rust 工具链（`cargo build --release --locked`）。

先运行环境诊断：

```powershell
yugfs doctor
```

确认当前目录所在卷满足 `fileSystem == "ReFS"` 且 `blockRefcounting == true`。若尚未准备 ReFS 工作卷，在**管理员终端**执行一次：

```powershell
yugfs volume create D:\YuG-Workspaces --size 100GB --auto-mount
```

将项目放入 `<宿主目录>\yugfs.volume\`（或物理 Dev Drive）内，后续全部日常操作均在**普通用户终端**执行。

---

## 2. 创建轻量化工作空间（默认模式）

无需编写 `.yug-workspace.toml`，无需识别语言，无需预先创建 Baseline：

### 场景 A：基于指定 Git 版本（默认）
```powershell
cd D:\YuG-Workspaces\yugfs.volume\projects\my-app

# 先只读预览，再正式创建（默认 Lightweight COW，基于 HEAD）
yugfs workspace create --name agent-a --dry-run --json
yugfs workspace create --name agent-a

# 基于指定分支并新建特性分支
yugfs workspace create --name agent-b --ref develop --new-branch feat/b
```
原生 Git 检出保证 CRLF/LF、`.gitattributes`、过滤器、LFS、子模块与大小写语义正确；对严格等价的大型资源文件直接走 ReFS COW，不带入来源未提交修改。

### 场景 B：派生当前工作空间状态（含未提交修改与本地依赖/构建产物）
```powershell
# 确认来源已停写（无编辑器/构建写入）后执行
yugfs workspace create --name agent-c --current --inherit-ignored safe --dry-run --json
yugfs workspace create --name agent-c --current --inherit-ignored safe
```
自动跳过 `.git`、`.env*`、密钥等敏感文件，拒绝冲突 Index 与中途变更；普通非 Git 目录同样适用。

### 场景 C：使用外部工具原生命令开发（透明共存）
创建完成后，直接进入返回的 `path` 运行项目原有命令：
- **官方 Cargo / `huacnlee/cargo` / `sccache`**：直接 `cargo build` / `cargo test` / `cargo run`，YuGFS 不修改环境变量或全局缓存。
- **.NET**：若继承了含绝对路径的 `obj/project.assets.json`，先运行原生 `dotnet restore`，再 `dotnet build` / `dotnet test`。
- **npm / pnpm**：npm 可直接 `npm run build`；pnpm 的外部 `.pnpm-store` 硬链接会被安全拒绝，使用默认 `--ref` 派生后运行原生 `pnpm install --offline` 即可透明共存。

### 场景 D：显式兼容模式（Standard）
在不支持 COW、跨卷或显式需要纯普通 Git Worktree 时，使用：
```powershell
yugfs workspace create --name plain-wt --mode standard
```

### 场景 E：为外部工具（如 T3 Code）已创建的 Worktree 继承状态
```powershell
yugfs workspace apply --worktree <同卷Worktree路径> --source . --dry-run --json
yugfs workspace apply --worktree <同卷Worktree路径> --snapshot v1 --dry-run --json
```
严格跳过所有 Git 跟踪路径与敏感文件，绝不覆盖外部 Worktree 已有源码。

---

## 3. 按需使用不可变 Snapshot

仅在需要保存稳定状态供多 Agent 重复派生或快速恢复时使用 Snapshot：

```powershell
# 创建不可变快照（自动保活 Git 提交引用，区分原始只读与保护只读属性）
yugfs snapshot create --name v1 --source . --source-stable --dry-run --json
yugfs snapshot create --name v1 --source . --source-stable --json

# 从快照派生新工作空间 / 恢复到新目录
yugfs workspace create --name agent-d --snapshot v1
yugfs snapshot restore v1 --name restored

# 查询、完整性深度校验、按保留数裁剪与异常恢复
yugfs snapshot list
yugfs snapshot info v1 --verify
yugfs snapshot prune --keep 5 --dry-run
yugfs snapshot recover --dry-run
```

---

## 4. 查看真实物理存储收益与清理

```powershell
# 整体统计与基于 FSCTL_GET_RETRIEVAL_POINTERS 的深度物理簇分析
yugfs stats
yugfs stats --deep
yugfs workspace stats agent-a --deep

# 安全移除（默认保护未提交修改、未保存 detached HEAD 与活跃租约）
yugfs workspace remove agent-a --dry-run
yugfs workspace remove agent-a

# 中断/崩溃后的安全恢复
yugfs workspace recover --dry-run
```

更多细节请参阅 [CLI 命令参考](cli-reference.md)、[运维与恢复手册](operations.md) 及 [架构变更与迁移指南](migration.md)。
