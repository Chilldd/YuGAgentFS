# 升级到 CLI JSON v2

新版移除了 `baseline` 命令、Project Profiles、BuildFacts 和 `.yug-workspace.toml` 解析。升级前先检查脚本、编辑器集成和本机 Skill。可用 `yugfs --version --json` 核对顶层 `schemaVersion`。

## 选择工作空间来源

| 之前的用途 | 现在的用法 |
|---|---|
| 从指定提交创建工作空间 | `yugfs workspace create --ref HEAD`，普通同卷 Git 工作树可加 `--mode standard` |
| 带上未提交的工作树状态 | 在来源目录执行 `yugfs workspace create --current`，先处理暂存区冲突 |
| 继承指定目录 | `yugfs workspace create --inherit-ignored paths --inherit target --dry-run --json`，确认范围后再去掉 `--dry-run` |
| 保存可重复派生的完整状态 | 停写后执行 `yugfs snapshot create --source . --source-stable --name stable`，再用 `yugfs workspace create --snapshot stable` |
| 给已有同卷 Git 工作树补充文件 | `yugfs workspace apply --worktree <目标> --source <来源> --dry-run --json`，核对跳过项与冲突 |

`workspace create` 不再接受 `--mode auto`、`--mode cached-copy`、`--task`、`--baseline`、`--source`、`--source-stable` 和 `--trust-config`。这些参数会返回退出码 2。独立 `clone` 的模式、`snapshot create` 的停写声明和 `workspace apply` 的来源参数仍有效。

文件继承不判断跨提交构建兼容性，也不重写包管理器元数据。依赖变更或存在绝对路径、目录联接时，优先在新工作空间使用原生构建工具恢复依赖。

## 数据和调用方

- 旧 `.yug/baselines/` 与 `.yug/baseline-records/` 不会被读取、转换或清理。需要复用其中的成果时，先用旧版工具恢复到独立工作树，核验后再创建新快照。不要直接重命名目录或修改登记文件。
- [CLI JSON v2](../../schemas/yugfs-cli-v2.schema.json) 移除了 `baselineCount`、`baselineId` 和普通工作树结果中的 `projects`、`tasks`、`transfers`、`nextActions`、`cacheComplete`。按 `actualMode`、`clonedBytes` 和 `copiedBytes` 判断实际传输。历史记录中的 `cached-copy` 仍可读。
- Rust 调用方用 `DeriveOptions` 进行通用派生，`Options` 仅用于普通 Git 工作树。见 [Rust 集成](configuration.md)。
