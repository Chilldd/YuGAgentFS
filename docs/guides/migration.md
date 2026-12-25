# 架构变更与迁移指南

本文档记录 YuGFS 从“构建缓存导向工作空间”重构为“**技术栈无关的通用轻量化 COW 工作空间引擎**”的架构变化、旧模块精简明细、CLI 收敛说明与旧数据迁移路径。

---

## 1. 新旧架构对比

| 维度 | 旧架构（M1–M4） | 新架构（通用 COW 重构） |
|---|---|---|
| **核心定位** | 以构建缓存继承为核心，按技术栈启用 Lightweight | 通用文件级 COW 工作空间引擎，解决多 Agent 并行开发的重复物理存储 |
| **默认模式** | `Mode::Standard`（仅源码检出） | `Mode::Lightweight`（通用 COW 派生，无需配置与 Baseline） |
| **前置条件** | 常需识别语言、配置 `.yug-workspace.toml` 或提前建 Baseline | **零配置、无 Baseline**；支持 Git 仓库与普通非 Git 目录 |
| **外部工具关系** | 按工具链是否自带全局缓存选择模式 | **完全透明共存**：不修改命令、环境变量、配置或全局缓存 |
| **快照能力** | 仅支持构建缓存 Baseline（与任务/Profiles 绑定） | 通用工作空间 Snapshot（与 Baseline 共享 `workspace/immutable/`，支持 Git 引用保活与原始只读属性恢复） |
| **存储统计** | 仅输出逻辑/克隆/写入字节 | 统一 Statistics：默认轻量统计（`OperationStats`）+ 可选 `FSCTL_GET_RETRIEVAL_POINTERS` 深度物理簇探针（`stats --deep`） |
| **VHDX 空间管理** | `doctor` 提示 `VHDX_BLOAT` | 补齐 `imageSparse` / 物理 Dev Drive 识别与纯只读安全预检 `volume compact-preflight` |

---

## 2. 旧模块精简与去留明细

| 模块 / 能力 | 原有职责 | 新架构中的替代能力 | 处理结果与原因 | 兼容性影响与迁移方式 |
|---|---|---|---|---|
| `profiles.rs` 中 `maven` / `gradle` / `python` / `cmake` / `go` 启发式、命令建议与 `safe_go_package_pattern` | 猜测 5 类未验证语言的构建目录、锁文件与任务命令 | `workspace::derive` 通用文件级 COW（技术栈无关） | **删除**（未实测且无缓存复用价值，停止技术栈适配扩张） | 普通工作空间直接使用 `yugfs workspace create [--current]`，无需语言 Profile |
| `profiles/build_facts.rs` 中 `maven` / `gradle` / `python` / `cmake` / `go` 工具链/锁文件/环境变量/缓存语义分支 | 为上述 5 类语言采集 `BuildFacts` | 通用派生不依赖 `BuildFacts` | **删除**（消除冗余分支，停止扩展 `BuildFacts`） | 仅保留 `nodejs`/`dotnet`/`rust`/`nsh` 供旧 `baseline apply --match compatible` 使用 |
| `profiles.rs` 内联 `check_sensitive` 规则表 | 单独维护敏感路径拒绝列表 | 统一复用 `derive::is_sensitive_path` | **替换**（消除双份维护漂移） | 无破坏性影响，敏感保护清单与 Snapshot 完全一致 |
| `profiles.rs`（`nodejs`/`dotnet`/`rust`/`nsh`）+ `profiles/build_facts.rs` + `profiles/pnpm.rs` | 旧版 Baseline 构建缓存继承、兼容性校验与 pnpm Rebase | 降为旧版显式兼容扩展，退出默认工作空间创建主链路 | **精简保留**（保障旧 `baseline create/apply` 与 `--mode cached-copy\|auto` 零破坏） | 旧用户可继续使用 `baseline` 命令；新工作流推荐 `workspace create` + `snapshot` |
| `workspace/baseline/**` | 旧版构建缓存基线（物理隔离于 `.yug/baselines/`） | 底层锁/记录/校验/恢复已抽至 `workspace/immutable/`，通用快照由 `workspace/snapshot/` 承接 | **保留兼容**（旧数据 100% 可读，不自动误解释为完整 Snapshot） | 历史 Baseline 继续支持 `list`/`info`/`remove`/`prune`/`recover`/`apply`；新快照统一使用 `yugfs snapshot` |
| `Mode::Standard` | 旧版默认普通 Git Worktree 模式 | `Mode::Lightweight`（通用 COW）成为默认 | **降为显式兼容选项**（`--mode standard`） | 不支持 ReFS 块克隆或显式需要普通 Git Worktree 时传 `--mode standard` |

---

## 3. CLI 迁移对照

| 旧用法 | 新版推荐用法 | 兼容性说明 |
|---|---|---|
| `yugfs workspace create --name a`（旧默认 `standard`） | `yugfs workspace create --name a`（现默认通用 Lightweight COW） | 如明确需要纯普通 Git Worktree，显式加 `--mode standard` |
| `yugfs workspace create --from develop --name b` | `yugfs workspace create --ref develop --name b` | `--from` 继续作为兼容别名保留 |
| `yugfs workspace create --mode lightweight --task cargo --source . --source-stable` | `yugfs workspace create --name c --current --inherit-ignored safe` | 无需 `--task` 与 `.yug-workspace.toml`；旧参数组合仍保持兼容 |
| `yugfs baseline create --name v1 --mode lightweight --task cargo --source . --source-stable` | `yugfs snapshot create --name v1 --source . --source-stable` | 新建快照推荐用 `snapshot`；旧 `baseline` 命令与数据继续保留 |
| `yugfs workspace create --mode lightweight --task cargo --baseline v1` | `yugfs workspace create --name d --snapshot v1` | 无需 `--task`；旧 `--baseline` 路由继续保留 |
| `yugfs baseline apply --worktree <p> ...` | `yugfs workspace apply --worktree <p> --source .` 或 `--snapshot v1` | `workspace apply` 技术栈无关且跳过所有跟踪路径；旧 `baseline apply` 继续保留 |
| —（过渡别名） | `yugfs workspace create ...` | `workspace derive` 保留为指向同一实现的兼容别名 |

---

## 4. 旧 Baseline 数据迁移与零数据丢失保障

1. **物理存储隔离**：历史 Baseline 位于 `<management_root>\baselines\` 与 `<management_root>\baseline-records\`；新版 Snapshot 位于 `<management_root>\snapshots\` 与 `<management_root>\snapshot-records\`，两者互不冲突。
2. **不自动转换**：旧 Baseline 仅包含受控构建缓存子集，**不会被自动解释为完整工作空间 Snapshot**。
3. **平滑迁移步骤**：
   - 已有旧 Baseline 无需立即删除，可继续通过 `yugfs baseline list/info/apply/remove/prune` 管理；
   - 需要保存完整工作空间状态时，直接在已停写工作空间执行 `yugfs snapshot create --name <name> --source . --source-stable`；
   - 确认不再需要历史缓存基线后，执行 `yugfs baseline prune --keep 0 --dry-run` 预览并安全清理。
