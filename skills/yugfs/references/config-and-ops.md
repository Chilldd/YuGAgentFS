# 受管卷运维、安全边界与旧兼容配置说明

## 1. 受管工作卷权限与日常运维

### 权限分工
- **需要管理员权限（须用户明确授权，不支持 `--dry-run`）**：`yugfs volume create`（至少 50 GiB、按 512 B 对齐、NTFS 宿主可用 ≥ 1 GiB，默认 `--sparse` 支持在线自动回收，可选 `--no-sparse` 与 `--auto-mount`）、`yugfs volume mount`、`yugfs volume automount enable|disable`。
- **普通用户可用**：受管卷挂载后，全部 `doctor`、`stats`、`volume list/info/compact-preflight`、`volume automount status`、`clone`、`init`、`workspace *`、`snapshot *`、`baseline *` 命令均可正常运行。

### 重启后恢复与开机自动挂载
- 动态 VHDX 重启后默认处于未挂载状态，此时 `yugfs` 会通过对象身份核验拦截写入，绝不回写宿主盘。
- 推荐管理员在建卷时加 `--auto-mount`，或对已有卷执行 `yugfs volume automount enable <volume-id>`，注册系统任务 `\YuG-Agents-FS\Mount-<volume-id>`（以 `SYSTEM` 权限开机静默执行 `yugfs.exe volume mount <id> --home <登记目录>`）。
- 手动恢复：管理员终端先 `yugfs volume list --json` 核对 ID，再运行 `yugfs volume mount <volume-id>`（仅核验身份并重挂，绝不重新格式化）。

### 稀疏 VHDX 在线自动回收与离线 Compact 预检
删除工作空间或 Snapshot 后，ReFS 卷内空间可立即复用：
- **默认稀疏动态 VHDX（`imageSparse: true`）**：使用 Windows 原生 `FSCTL_SET_SPARSE` + `OPEN_VIRTUAL_DISK_FLAG_SUPPORT_SPARSE_FILES_ANY_FS` 挂载，在保持卷读写挂载且无常驻服务的前提下由系统自动将已释放空间归还宿主盘，不影响仍被引用的 COW 共享块。
- **既有普通动态 VHDX（`imageSparse: false`）**：保持兼容不被自动转换，宿主 NTFS 实际分配量不会自动收缩，需要离线压缩回收（物理 ReFS Dev Drive 无此问题）。
- `volume list/info` 与 `doctor` 分别汇报 `volumeUsedBytes`（卷内使用量）、`imageLength`（镜像逻辑大小）与 `hostAllocatedBytes`（宿主实际分配量）。

1. **只读预检**（检查管理员权限、对象身份、活跃工作空间租约/锁是否为 0、挂载状态、膨胀比与宿主余量）：
   ```powershell
   yugfs volume compact-preflight <volume-id> --json
   ```
2. **仅当 `data.canCompact == true` 且获得用户明确授权后**，按顺序执行离线压缩：
   - 先用 `yugfs workspace remove` / `yugfs snapshot prune` / `yugfs baseline prune` 清理卷内冗余；
   - 关闭所有占用该卷的终端、IDE、构建进程与 Agent；
   - 管理员 PowerShell 安全分离镜像（`Dismount-VHD -Path <storage.vhdx>`）→ 执行 `Optimize-VHD -Path <storage.vhdx> -Mode Full`；
   - 管理员运行 `yugfs volume mount <volume-id>` 恢复挂载。
3. **严禁**在挂载状态下压缩、移动或直接删除 `storage.vhdx`，严禁在有活跃租约/句柄占用时强制分离镜像。

---

## 2. 通用派生的内置安全边界

通用工作空间派生（`workspace create` / `workspace derive` / `snapshot create`）无需配置文件即可安全运行，并内置以下不可绕过的保护规则：

- **敏感文件默认跳过/拒绝**：`.git`、`.env`、`.env.*`、`*.pem`、`*.key`、`*.pfx`、`*.p12`、`*.p8`、`*.jks`、`*.keystore`、`id_rsa`、`id_ed25519`、`id_dsa`、`id_ecdsa` 等，跳过原因均结构化记录在 `stats.skipReasons`。
- **硬链接策略**：
  - 来源树内闭合硬链接：默认 `preserve-internal`（主成员 COW/复制到目标新文件后，在目标树内重建同组硬链接，保持别名语义且源目标完全写隔离）。
  - 指向来源树外的硬链接（如 pnpm 指向外部 `.pnpm-store`）：一律拒绝（`UNSUPPORTED_FILE`），绝不跨工作空间共享可写硬链接。
- **链接与重解析点**：外部 Junction/Symlink 与未知 Reparse Point 一律拒绝或跳过，绝不跟随递归克隆。
- **来源一致性**：`--current` 内置采集前后树指纹与 HEAD 复核、`snapshot create` 要求显式传 `--source-stable`，中途变更报 `SOURCE_CHANGED`；遇到冲突 Index 报 `CONFLICTED_INDEX`；暂存区变更默认拒绝（除非显式传 `--allow-staged-flatten`）。
- **保持 `YUGFS_HOME` 一致**：若使用自定义 `YUGFS_HOME`，所有查询、删除、恢复与本地统计命令必须沿用同一值。
- **本地统计故障隔离与持久化诊断**：统计数据库位于 `<YUGFS_HOME>/stats/observability.sqlite3`（可通过 `YUGFS_STATS=off` 禁用、`YUGFS_STATS_HIDE_PROJECT_NAME=1` 隐藏项目显示名）；统计写入失败不会影响任何核心业务退出码，失败诊断持久化至 `<YUGFS_HOME>/stats/diagnostics.jsonl` 并可通过 `yugfs stats status --json` 排查。
- **External Apply 异常恢复安全边界**：恢复时必须成功获取目标当前 Git 保护集合，对已发布文件在独占句柄下校验 `FileId + size + mtime + creationTime + ChangeTime + SHA-256`，对 staging 文件按持久化日志所有权证明核验；任何无法确认所有权或被用户原地编辑的文件均强制保留。

---

## 3. 旧 Baseline 与 `.yug-workspace.toml` 兼容说明

- **无需配置即可使用**：新版通用工作空间派生与 Snapshot 不要求 `.yug-workspace.toml`，也不要求先创建 Baseline。
- **历史数据保留**：原有 `.yug/baselines/` 与 `.yug/baseline-records/` 与新版 `.yug/snapshots/` 物理隔离，旧 Baseline 继续可读并通过 `yugfs baseline list|info|remove|prune|recover|apply` 兼容，不会丢失已有数据，也不会被自动误解释为完整工作空间 Snapshot。
- **旧配置文件（仅在显式使用旧 `baseline` 兼容命令且传 `--trust-config` 时生效）**：
  - 引擎仅读取目标提交的 Git Blob（`git show <commit>:.yug-workspace.toml`），未提交本地文件不生效；
  - 启用 `--trust-config` 前必须先用 `git show <commit>:.yug-workspace.toml` 审阅目标提交配置；
  - 永远不可覆盖 `.git`/`.env*`/密钥路径/跨卷路径等硬安全边界。
