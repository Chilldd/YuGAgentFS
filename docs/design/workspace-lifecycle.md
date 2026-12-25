# 工作空间生命周期与安全删除设计

> 配套文档：[总体系统架构](architecture.md) · [存储引擎](storage-engine.md) · [受管工作卷](volume-manager.md) · [Project Profiles](project-profiles.md) · [CLI JSON Schema v1](../../schemas/README.md)

工作空间生命周期模块（`crates/core/src/workspace/lifecycle/`）负责记录持久化、只读巡检、协作式租约（`WorkspaceLease`）、安全删除（`workspace remove`）、中断/失败恢复（`workspace recover`）以及独立的 Git 工作树修剪（`workspace prune-git`）。核心设计原则是：**绝不静默销毁任何未明确证明可重建的用户成果，绝不将路径前缀或目录名当作删除授权**。

---

## 1. 记录状态、巡检状态与使用态分层模型

生命周期信息拆分为三个正交维度，分别表达“持久化进度”、“综合健康状态”与“当前活跃占用状态”：

| 维度 | 枚举与取值（JSON `kebab-case`） | 来源与含义 |
|---|---|---|
| **持久化记录状态**（`RecordState`） | `creating`、`ready`、`failed`、`cancelled`、`removing` | 原子写入 `<管理根>/records/<workspaceId>.json`；统一经 `begin_workspace` 先落盘操作意图记录，再逐级创建目标父目录/目标目录并记录 `Id`，随后执行 `git worktree add` 或目录派生；外部 Apply 在写入前同样落盘 `apply-intents/<opId>.json` 并在校验完成后清理 |
| **综合健康状态**（`WorkspaceStatus`） | `ready`、`in-progress`、`incomplete`、`missing`、`unregistered`、`identity-mismatch` | 只读巡检（`inspect_record`）综合实时锁、目录对象身份（`Id`）、`RecordState` 与 `git worktree list` 计算得出；仅 `incomplete` 与 `missing` 标记 `recoverable = true` |
| **实时使用状态**（`UsageState`） | `creating`、`removing`、`building`、`leased`、`idle`、`unknown` | 向调用方与删除预检暴露当前工作空间是否正被占用或存在未知风险 |

### `UsageState` 判定优先级

巡检阶段按以下严格优先级推导 `UsageState`（`crates/core/src/workspace/lifecycle/inspect.rs`）：

1. 跨进程操作锁检测本身失败 → `unknown`
2. 存在活跃跨进程操作锁（`WorkspaceLock` 被占用）→ 记录态为 `creating` 则 `creating`，其余归为 `removing`
3. 探测到活跃构建锁（`active_build_detected == Some(true)`）→ `building`
4. 存在至少一个活跃 `WorkspaceLease` → `leased`
5. 记录态停留在 `removing` 或 `creating` → 对应 `removing` / `creating`
6. 租约检测失败、构建锁探测失败（`None`）或目录身份冲突（`identity-mismatch`）→ `unknown`
7. 以上均无异常且空闲 → `idle`

---

## 2. 工作空间安全删除模型

工作空间清理严格区分四类操作路径，避免将“常规清理”与“强制销毁”或“异常恢复”混为同一逻辑：

| 操作路径 | 典型入口 | 核心前置条件 | 目录与缓存删除方式 |
|---|---|---|---|
| **正常安全删除** | `yugfs workspace remove <目标>` | 目录身份锚定、路径合法且无嵌套、无活跃操作锁、无活跃租约、无活跃构建锁、Git 正常登记且未锁定、`.git` 为普通文件、无未提交修改/未跟踪文件/未知忽略文件、Detached HEAD 已被持久引用保存、已登记受管缓存安全核验通过 | **禁止清空整树**：先精准清理已登记受管缓存与严格匹配的引擎临时对象 → 二次复检 Git 状态 → 调用 `git worktree remove -- <path>`（`WorktreeRemoveMode::Safe`，绝不自动降级强制删除）→ 复查 `git worktree list` 注销状态 → 仅当残留空目录且 `Id` 匹配时移除空目录 |
| **强制删除** | `yugfs workspace remove <目标> --force` | 仍须满足全部不可绕过的基础安全边界；允许显式跳过脏工作树、未知忽略文件、未保存 Detached HEAD、Git 锁定、活跃租约（记告警）与活跃构建锁（记告警）；单目标采用轻量 JSON 索引定位（O(1)）并跳过对无关兄弟工作空间的 Git 扫描 | 先基于已验证父句柄执行有界并发单遍 `clear_dir_verified(&dir_handle, &rec.id, Some(".git"))`（利用 `FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE` 与 `FILE_ID_BOTH_DIR_INFO`，绝不跟随外部 Junction 逃逸），再调用 `git worktree remove --force`（已锁定则为 `--force --force`）精确注销；若 Git 注销失败或 `.git` 损坏，则按句柄身份执行 `remove_tree_verified` 并发出显式警告，**绝不自动执行全局 `git worktree prune`** |
| **异常恢复** | `yugfs workspace recover [目标] [--force] [--dry-run]` | 仅处理 `recoverable = true`（`incomplete` 或 `missing`）的工作空间，跳过 `ready` / `in-progress` / `identity-mismatch` / `unregistered`；非 `--force` 下同样保护活跃租约、活跃构建锁、脏文件、未知忽略文件、未保存 Detached HEAD；仅当尚未完成 Git 检出且目录内仅含空目录或引擎 `.yugfs-*` 临时项时，允许清理未登记空壳目录 | 清理中断残留并删除空壳新建分支（仅当该分支由本次创建且未产生新提交、未被其他工作树占用）；无指定目标时同步扫描 `<管理根>/apply-intents/*.json` 恢复中断的 External Apply（按精确 `Id` 与专属 staging 前缀仅清理确认归属本次操作的内容，绝不删除已有目录或用户替换文件）；若无损坏记录且项目无活跃操作，一并清理 `<管理根>/workspaces/<repo-key>/` 下的孤立 `.yugfs-*` 临时残留 |
| **已登记受管缓存清理** | 正常安全删除的内部子步骤 | 仅限创建记录登记在 `managed_cache_paths` 中的相对路径，且实时 `Id` 匹配 `managed_cache_ids`、无重解析点、无敏感文件、无活跃 Cargo 构建锁 | 逐项验证目录身份与构建锁后执行 `clear_dir_verified` + `remove`，同步清理缓存父目录中的 `.yugfs-*` 引擎临时残留 |

### 2.1 `--force` 绝对不可绕过的基础安全边界

即使调用方显式传入 `--force`，以下基础安全防线也**永不放宽**（`crates/core/src/workspace/lifecycle/remove.rs` 与 `record.rs`）：

1. **目录对象身份锚定**：`WorkspaceStatus::IdentityMismatch`、目标跨卷、目标类型变为文件或重解析点、或执行前句柄 `id(&dir_handle) != rec.id` 时，一律返回 `PATH_UNSAFE` 阻断，防止同名目录重建或链接偷换导致的越界删除。
2. **受管路径合法性校验（`validate_removable_path`）**：拒绝叶目录名为 `yugfs.volume` 或 `.git`、与主仓 `main_repo` 存在重叠、或位于管理根内但父目录不是 `<管理根>/workspaces/<project>` 的路径。
3. **跨工作空间嵌套/重叠防护（`check_nested_workspaces`）**：核对全部已登记记录，若目标与另一已登记工作空间存在路径重叠、目录 `Id` 冲突或目录祖先链嵌套，立即返回 `PATH_UNSAFE` 阻断。
4. **跨进程操作互斥锁（`WorkspaceLock`）**：若目标工作空间正被另一进程创建或清理，返回 `WORKSPACE_IN_USE` 阻断。
5. **当前工作目录保护**：若当前进程的 `current_dir` 位于目标工作空间内（`inside_directory`，不误拦截目标的父目录），返回 `FILE_IN_USE` 阻断。
6. **句柄锚定防逃逸清理**：清理目录内容时始终通过 `clear_dir_verified` / `remove_tree_verified` 基于已打开父句柄逐层操作，绝不跟随树内重解析点/Junction 删除边界外目标。
7. **被占用分支保护**：传 `--delete-branch` 时，若目标分支正被其他工作树检出，返回 `BRANCH_IN_USE` 阻断。

### 2.2 非 `--force` 安全删除的 TOCTOU 收紧流程

```mermaid
flowchart TD
    A["获取 WorkspaceLock + 持锁二次 inspect_record"] --> B["基础安全校验（身份 / 路径 / 嵌套 / CWD）"]
    B --> C["检查活跃 Lease + 活跃构建锁 + Git 登记/锁定 + .git 普通文件"]
    C --> D["首次 git::preflight_status 文件分类 + Detached HEAD 持久引用检查 + 受管缓存安全扫描"]
    D --> E["持久化 RecordState::Removing"]
    E --> F["精准清理已登记受管缓存与 .yugfs-* 引擎临时对象"]
    F --> G["二次 git::preflight_status 复检（收紧 TOCTOU 窗口）"]
    G --> H["git worktree remove -- 路径（WorktreeRemoveMode::Safe，不降级）"]
    H --> I["复查 git worktree list 注销状态 + 确认残留为空且 Id 匹配后删空目录"]
    I --> J["删除记录文件 + 清理过期租约 + 清理空项目目录"]
```

若在阶段 `G` 复检中发现新写入的修改、未跟踪文件或未知忽略文件，或阶段 `H` 被 Git 拒绝，立即中止并保留目录与全部数据，不向 `--force` 降级。

---

## 3. Detached HEAD 持久引用可达性保护

工作空间常以 `--detach` 方式从特定 Commit 派生，若 Agent 或开发者在 Detached HEAD 上提交了新 Commit 但尚未建分支，直接删除工作空间将导致提交变成悬空对象并在 GC 后丢失。

### 3.1 判定机制（`git::commit_saved_by_persistent_ref`）

对处于 Detached HEAD 的工作空间，读取实际 `HEAD` OID 后执行：

```text
git for-each-ref --count=1 --format=%(refname) --contains <full_oid> refs/heads refs/tags refs/remotes
```

- **仅认可持久引用**：本地分支（`refs/heads`）、标签（`refs/tags`）和远程跟踪引用（`refs/remotes`）。
- **明确不将 reflog 当作持久保护**：reflog 受过期策略（`gc.reflogExpire`）影响且无法跨机器同步，在工作空间被移除后其专属 HEAD reflog 亦随之消失，因此绝不视为提交已保存。

### 3.2 `HeadPreservation` 四态模型

| 状态（`HeadPreservation`） | 触发条件 | 非 `--force` 删除/恢复行为 |
|---|---|---|
| `on-branch` | 工作树检出在正常本地分支上（`!detached && branch.is_some()`） | 放行 |
| `saved-by-ref` | 处于 Detached HEAD，且当前提交被至少一个 `refs/heads` / `refs/tags` / `refs/remotes` 可达 | 放行（`detachedCommitSaved = true`） |
| `unsaved-detached` | 处于 Detached HEAD，且当前提交未被任何持久引用可达 | **阻断**，返回 `UNSAVED_COMMITS` 并输出 `git -C "<path>" switch -c <新分支名>` 保存提示 |
| `unknown` | 无法读取 `HEAD` 或持久引用查询失败 | **保守阻断**，返回 `UNSAVED_COMMITS` 要求人工核实或 `--force` |

---

## 4. 文件分类保护策略

`git::preflight_status` 在禁用外部 `clean`/`process` 过滤器（`command_without_filters`）且不递归子模块脏检查的前提下执行 `git status --porcelain=v1 -z --ignored=matching --untracked-files=all --ignore-submodules=dirty`，并由 `classify_worktree_status` 将工作树内对象划分为六类差异化处理：

| 文件类别 | 识别依据 | 正常安全删除策略 | `--force` 删除策略 |
|---|---|---|---|
| **已跟踪未提交修改** | Porcelain 非 `??`/`!!` 条目（正确消费 `R`/`C` 重命名/复制的源路径段） | 阻断并返回 `DIRTY_WORKSPACE` | 允许删除 |
| **未跟踪文件** | Porcelain `??` 条目，排除严格匹配的引擎临时对象 | 阻断并返回 `DIRTY_WORKSPACE` | 允许删除 |
| **未知忽略文件** | Porcelain `!!` 条目，排除已登记受管缓存前缀与引擎临时对象（典型如 `.env`、本地密钥、手工导出数据、未纳入托管的产物） | 阻断并返回 `UNKNOWN_IGNORED_FILES`（附前 5 项样本） | 允许删除 |
| **已登记受管缓存** | 位于创建记录 `managed_cache_paths` 内（大小写不敏感路径前缀匹配） | 核验目录 `Id == managed_cache_ids[key]`、递归扫描无敏感文件（`profiles::check_sensitive`）、无活跃构建锁后精准删除；`Id` 不符报 `PATH_UNSAFE`，含敏感文件报 `UNKNOWN_IGNORED_FILES` | 随整树句柄安全清空 |
| **工具临时对象** | `is_operation_temp_name` 严格匹配 `.yugfs-<pid_hex>-<nanos_hex>-<seq_hex>`（全部小写十六进制且 `nanos_hex` 长度 `>= 8`） | 不计入未跟踪或未知忽略阻断，在缓存清理阶段按句柄身份清除；用户自建的同前缀目录（如 `.yugfs-backup`）不匹配该格式，受正常保护 | 随整树句柄安全清空 |
| **正常 Git 跟踪工作树文件** | 由 Git 索引管理且无修改 | 交由 `git worktree remove -- <path>` 统一核验与移除 | 句柄安全清空后由 Git 注销 |

---

## 5. 活跃构建锁探测与轻量级 `WorkspaceLease` 机制

### 5.1 活跃构建锁探测（`lifecycle/lock.rs`）

针对 Cargo / NSH 等使用 `.cargo-lock` 文件锁的构建场景，引擎扫描 `target` 与所有 `managed_cache_paths`（递归深度不超过 2 层，跳过 `.git`、`node_modules`、`deps`、`build`、`incremental`、`.fingerprint`、`examples`）：

- **只读巡检**：`has_active_build_lock_once` 以非阻塞方式尝试探测 `.cargo-lock`（优先只读句柄 `try_lock_file`，若遇权限拒绝 `osCode = 5` 回退可写句柄探测），命中占用则将 `activeBuildDetected` 标为 `true`、`usageState` 标为 `building`。
- **删除/恢复/捕获预检**：`check_activity_locks` 采用 `1000 ms` 总超时、`100 ms` 重试间隔与 `25 ms` 取消切片轮询，持续被占用则返回 `FILE_IN_USE`。

### 5.2 轻量级 `WorkspaceLease` 机制（`lifecycle/lease.rs`）

为防止后台 Agent、编排器或外部测试任务在使用工作空间期间被其他自动化流程提前删除，引擎提供跨进程持久化的轻量级租约机制，元数据存放在 `<registry>/leases/<sha256(workspace_id)>/`：

| 租约类型 | 创建入口 | 存储与存活性判定 | 释放与失效回收 |
|---|---|---|---|
| **句柄锁租约（`lock_backed = true`）** | Rust Library `acquire_lease` / `acquire_lease_by_id` 返回 RAII `WorkspaceLease` | 同时创建 `<leaseId>.lock`（持有 `LockFileEx` 排他锁）与 `<leaseId>.json`；巡检通过非阻塞尝试获取排他锁判定 `active` | 持锁对象调用 `.release()` 或 `Drop` 时清理；**进程崩溃时内核自动释放文件锁**，下次巡检/获锁自动判定失效并回收；禁止其他进程通过 `release` 强制释放仍持系统锁的活跃租约 |
| **外部持久化租约（`lock_backed = false`）** | CLI `yugfs workspace lease acquire <目标> --holder <方> --purpose <用途> [--pid <PID>]`（对应 `acquire_external_lease`） | 仅原子发布 `<leaseId>.json`；若指定 `--pid`，通过 Win32 `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `GetExitCodeProcess == STILL_ACTIVE` 判定宿主进程存活（权限拒绝 `ERROR_ACCESS_DENIED` 保守判为存活）；若未传 `--pid`（`pid = 0`）则保持活跃直至显式释放 | 通过 `yugfs workspace lease release <目标> <leaseId>` 显式释放，或绑定的宿主 PID 退出后自动判定失效并被 `cleanup_stale_leases` 清理 |

在 `workspace remove` 与 `workspace recover` 的非 `--force` 模式下，只要检测到任意 `active = true` 的租约，立即返回 `WORKSPACE_IN_USE` 并列出租约摘要（`leaseId` / `holder` / `purpose` / `pid`）；传入 `--force` 时记录告警后继续。

> [!IMPORTANT]
> **协作式保护的明确边界**：`WorkspaceLease` 与 `.cargo-lock` 探测均属于**参与式 / 协作式**占用保护机制，旨在协调 `yugfs` 与遵循租约协议的 Agent、调度器及受控构建任务。它们**无法拦截任意未接入协议的外部进程**（例如用户在独立终端、IDE 或第三方脚本中直接打开、编辑或运行构建程序）。对于未持租约且未触发操作系统文件占用冲突的外部进程，删除安全性仍依赖上述 Git 状态、未知忽略文件与 Detached HEAD 保护。

---

## 6. Git 全局清理限制原则与独立 `workspace prune-git` 流程

### 6.1 为何严禁自动执行 `git worktree prune`

在工作空间目录已被手工删除、`.git` 元数据损坏或 `git worktree remove` 单工作树注销失败时，部分工具习惯顺手执行 `git worktree prune --expire now`。这种做法存在严重的跨工作树连带风险：

- `git worktree prune` 作用于**整个主仓库**而非单个工作空间；
- 若同一仓库下存在其他工具创建的工作树、或位于暂时未挂载受管卷/离线磁盘上的工作树，自动执行 `git worktree prune --expire now` 会将其 `.git/worktrees/<name>` 管理元数据一并抹除，破坏外部工作树完整性。

因此，本引擎确立硬约束：**`workspace remove` 与 `workspace recover` 在任何分支（含 `--force`）下均严禁自动执行 `git worktree prune`**；遇到无法通过单工作树接口注销的情况时，仅在 `warnings` 中明确说明并指引用户使用独立显式命令。

### 6.2 独立显式 `workspace prune-git` 流程（`lifecycle/prune_git.rs`）

命令语法：

```powershell
yugfs workspace prune-git [--repo <路径>] --dry-run
yugfs workspace prune-git [--repo <路径>] --yes
```

1. **禁止静默执行**：`PruneGitOptions` 强制要求 `dry_run = true` 或 `yes = true` 二选一，两者皆假直接返回 `INVALID_ARGUMENT`。
2. **归属交叉标注**：通过 `git worktree list --porcelain -z` 列出全部 `prunable` 工作树，并与当前卷的 `yugfs` 工作空间记录交叉比对，为每条候选项标注 `managedByYugfs`、`locked`、`lockReason` 与 `pruneReason`。
3. **外部工作树显式预警**：只要候选项中出现任何 `managedByYugfs == false` 的条目，立即在 `warnings` 中提示存在非受管外部工作树或离线路径工作树，要求操作者核对预览输出。
4. **预览与执行分离**：`--dry-run` 仅运行 `git worktree prune --dry-run --verbose --expire now`（`pruned = false`）；用户核对无误后显式传 `--yes` 才执行 `git worktree prune --verbose --expire now`（`pruned = true`）并回传原始输出。
