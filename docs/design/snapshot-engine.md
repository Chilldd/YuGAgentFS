# Snapshot Engine 与共享不可变基础设施设计

> 配套文档：[总体系统架构](architecture.md) · [存储引擎](storage-engine.md) · [工作空间生命周期](workspace-lifecycle.md) · [CLI 命令参考](../guides/cli-reference.md)

---

## 1. 设计目标与产品定位

Snapshot Engine 将此前局限于特定构建缓存的 Baseline 能力，演进为**技术栈无关的通用工作空间快照**能力：
- **可选能力，非前置条件**：常规开发可直接从当前稳定工作空间或指定 Git 版本派生；Snapshot 适用于需要固定某一时刻状态、多 Agent 重复派生或快速回滚恢复的场景。
- **同时支持 Git 仓库与普通非 Git 目录**：通过目录对象 ID 精确判断来源是否为 Git 根，避免被祖先 `.git` 误判。
- **诚实边界**：Snapshot 仅捕获允许继承的工作空间文件与必要 Git 提交引用，**不捕获进程内存、运行中应用状态或项目目录外的全局缓存**，也不将文件级 COW 宣称为 OS 级原子目录快照。

---

## 2. 共享不可变基础设施（`crates/core/src/workspace/immutable/`）

为避免 Baseline 与 Snapshot 维护两套重复的锁、发布、校验与恢复代码，底层通用机制统一抽取至 `workspace/immutable/`：

| 子模块 | 职责 | 复用方 |
|---|---|---|
| `lock.rs` | `ImmutableLock`（基于 `LockFileEx` 的共享读锁 `try_shared`、排他写/删锁 `try_exclusive`、写锁状态检测 `is_write_locked` 与安全删除 `unlink`） | Baseline、Snapshot |
| `record_io.rs` | 临时文件 + `sync_all` + 不覆盖/原子替换持久化、`select_by_target`（ID/路径/名称定位与歧义报错）、`validate_managed_item_path`、空项目目录安全清理 | Baseline、Snapshot |
| `integrity.rs` | `VerifyMode`（默认 `FullSha256`；`FastTrusted` 未建立可信边界时自动回退全量复核）、`compute_manifest_digest`（清单防篡改摘要）、树只读保护/解除封装 | Baseline、Snapshot |
| `recovery.rs` | 通用状态机恢复、孤立 `.yugfs-*` 临时残留清理、幂等重入保护 | Baseline、Snapshot |

---

## 3. 存储布局与版本化 Manifest

Snapshot 与历史 Baseline 在物理目录与记录层面完全隔离，确保旧 Baseline 100% 保持只读可读且不被误解释为完整 Snapshot：

```text
<management_root>/
  snapshots/<project-key>/<name>-<short>/tree/   # 不可变快照内容目录（全树加保护只读属性）
  snapshot-records/<snapshot-id>.json            # 版本化 SnapshotManifest (formatVersion: 1)
  snapshot-records/.lock-<snapshot-id>           # ImmutableLock 锁文件
  baselines/<project-key>/...                    # 历史 Baseline 目录（保持只读兼容）
  baseline-records/...                           # 历史 Baseline 记录（保持只读兼容）
```

### `SnapshotManifest`（`formatVersion: 1`）核心字段

- **身份与来源**：`snapshotId`、`name`、`project`、`sourceWorkspace`、`sourceWorkspaceId`、`isGitRepo`、`sourceCommit`、`gitKeepRef`。
- **捕获范围与文件语义**：
  - `captureScope`：`mode`、`includeUntracked`、`includeIgnored`、`excludedPatterns`、`skippedCount`。
  - `fileSemantics`：`hardlinkPolicy`（默认 `preserve-internal`）、`originalReadonlyPaths`（来源原本的只读文件相对路径列表）、`internalJunctions`、`sparseFileCount`。
- **规模与存储统计**：`fileCount`、`dirCount`、`logicalBytes`、`storageStats`（复用 `storage::Counts`）。
- **完整性与状态**：`integrity`（`algorithm: "sha256"`、`treeDigest`、`manifestDigest`、`immutabilityMode`、`sourceStabilityNote`）、`state`（`RecordState`）、`status`（`Ready` / `InProgress` / `Incomplete` / `Missing` / `IdentityMismatch` / `Tampered`）、`lastError`。

---

## 4. 关键正确性机制

### 4.1 Git 对象可达性保活
当来源为 Git 工作空间时，仅保存工作目录文件无法在 `git gc` 后可靠恢复 Git 状态。Snapshot 创建时会在主仓通过 CAS（`git update-ref --no-deref <ref> <commit> ""`）创建受管隐藏引用：
```text
refs/yugfs/snapshots/<snapshot-id>  ->  <source_commit>
```
确保快照存续期间目标提交及相关对象始终可达；在 `snapshot remove`、`prune` 或 `recover` 清理该快照时，先核验引用名与当前指向提交未被外部篡改，再执行 CAS 删除（`git update-ref --no-deref -d <ref> <expected>`），避免误删被外部修改的引用。

### 4.2 原始只读属性与保护只读属性分离
1. **发布前**：调用 `storage::platform::collect_readonly_paths` 记录来源目录中原本带有 `FILE_ATTRIBUTE_READONLY` 的相对路径列表，写入 `fileSemantics.originalReadonlyPaths`。
2. **发布后**：对快照内容目录递归设置保护性只读属性，防普通误写。
3. **派生/恢复时**：`materialize_to_dir` 将整棵 `tree/` 单次克隆至同卷暂存兄弟目录（保留跨顶层目录闭合硬链接语义），**发布前在暂存区复核整棵暂存树的 SHA-256 摘要与文件数**（防校验完成到实际派生之间的并发篡改）并清除保护只读、按清单精确恢复原始只读属性，随后通过 `reopen_owned` + `publish` 原子移入目标目录（跳过 `.git`）；任何只读属性恢复失败均作为硬错误返回，绝不静默忽略。

### 4.3 完整性校验与可信边界
- **默认强校验（`FullSha256`）**：发布时通过 `hash_tree_contents_with_hardlinks` 计算流式 SHA-256 树摘要与清单防篡改投影摘要 `manifestDigest`；读取、派生、恢复或 `snapshot info --verify` 时在共享读锁下复核，任何内容改动（含同大小同时间戳改写）或清单篡改均立即阻断并返回 `SNAPSHOT_TAMPERED` / `SOURCE_CHANGED`。
- **安全边界声明**：只读属性与 SHA-256 校验用于防止常规误写、静默损坏和校验-物化竞态，**不构成针对同权限恶意进程的安全隔离机制**。
- **绝不以 size/mtime/readonly 替代内容校验**：`VerifyMode::FastTrusted` 预留给未来结合可信隔离存储与可靠变更日志的快速路径；当前未满足可信边界时自动回退至 `FullSha256`。

### 4.4 故障回滚与并发隔离
- 读取/派生期间持有 `ImmutableLock::try_shared`，并发删除请求（`try_exclusive`）被安全拒绝。
- 创建与恢复前先持久化操作意图记录，并在注册 Git Worktree 之前完成目标卷克隆能力预检（避免失败后遗留半注册 Worktree）。
- `snapshot restore` 默认派生到新工作空间（绝不覆盖现有目录）；若为 Git 快照，执行 `git worktree add --no-checkout --detach` → `git read-tree HEAD` → `materialize_to_dir` → `git update-index -q --refresh`；物化失败时保留现场并记录错误状态交由受控恢复处理，避免误删并发新增数据。
