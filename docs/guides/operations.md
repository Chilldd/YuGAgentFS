# 团队日常运维与故障恢复手册

本手册面向在团队或个人长期开发环境中维护 `YuG-Agents-FS` 受管工作卷与工作空间的运维与开发人员。

---

## 1. 权限分工边界

| 操作类别 | 所需权限 | 说明 |
|---|---|---|
| `volume create` | **管理员** | 创建动态 VHDX、初始化 GPT、格式化 ReFS 并建立目录挂载点（加 `--auto-mount` 可同步注册开机自动挂载） |
| `volume mount` | **管理员** | Windows 重启后恢复已登记受管卷的目录挂载 |
| `volume automount enable/disable` | **管理员** | 开启或关闭受管卷的 Windows 任务计划程序开机自动挂载 |
| `doctor`、`volume list/info`、`volume automount status`、`clone`、`init`、`workspace *`、`baseline *` | **普通用户即可** | 卷挂载完成后，所有日常操作与状态查询无需管理员权限；跨进程协调锁已支持跨权限协同 |

> [!TIP]
> 建议仅在首次初始化机器或系统重启后打开一次管理员终端完成挂载，日常开发与 Coding Agent 运行一律使用普通用户权限终端。

---

## 2. 登记目录一致性（`YUGFS_HOME`）

- 默认登记目录：`%LOCALAPPDATA%\YuG-Agents-FS`（记录受管卷身份、管理根映射等元数据）。
- 若通过环境变量 `YUGFS_HOME` 指定了自定义登记目录，**后续所有查询、重挂、工作空间与基线命令都必须沿用同一 `YUGFS_HOME`**，否则会找不到对应卷或工作空间登记。
- **构建产物与测试卷隔离**：若你在源码仓库内测试受管卷，请将受管镜像与登记目录放在独立的持久化目录（不要放在 `target/` 下），避免执行 `cargo clean` 时误删镜像或登记记录。

---

## 3. 系统重启后恢复挂载与开机自动挂载

Windows 重启后，动态 VHDX 镜像默认处于**未挂载（Detached）**状态。此时挂载目录入口可能仍表现为普通空文件夹，但 `yugfs` 会通过卷身份核验自动阻断写入，不会误写入宿主盘。

### 3.1 开启开机自动挂载（推荐）

可在建卷时直接加 `--auto-mount`，或对已有受管卷在**管理员终端**执行一次：

```powershell
yugfs volume automount enable <volume-id>
```

该命令通过 Windows Task Scheduler 2.0 原生接口在 `\YuG-Agents-FS\Mount-<volume-id>` 注册系统启动任务：
- 以 `NT AUTHORITY\SYSTEM` 最高权限静默运行，直接调用当前 `yugfs.exe volume mount <volume-id> --home <登记目录>`（不经过外部 shell）；
- 允许电池供电开机运行，失败最多自动重试 3 次，不影响普通用户查看任务状态（`yugfs volume automount status <volume-id>`）。
- 若之后移动或替换了 `yugfs.exe` 位置，`yugfs doctor` 会发出提醒，管理员重新执行一次 `yugfs volume automount enable <volume-id>` 即可更新路径。
- 如需关闭，管理员执行 `yugfs volume automount disable <volume-id>`。

### 3.2 手动恢复挂载步骤
1. 普通或管理员终端运行诊断，确认未挂载的受管卷 ID：
   ```powershell
   yugfs doctor
   yugfs volume list --json
   ```
2. 在**管理员终端**执行恢复挂载：
   ```powershell
   yugfs volume mount <volume-id> --json
   ```
3. 核对返回结果中 `mounted: true` 且 `blockRefcounting: true`。此操作仅核验 `VirtualDiskId` 与卷 GUID 并恢复目录映射，**绝不会重新格式化**，原有项目、基线与工作空间数据完好保留。

---

## 4. 动态 VHDX 空间监测与手动压缩

### 4.1 为什么删除工作空间后宿主磁盘空间没立刻变小？
- 删除工作空间或旧基线后，失去最后引用的数据块会在 **ReFS 卷内部立即释放并可复用**。
- 但动态 VHDX 文件（`storage.vhdx`）的长度在宿主 NTFS 分区上**不会自动收缩**。因此必须分别关注：
  - `freeBytes`（ReFS 卷内可用空间）
  - `hostAllocatedBytes`（VHDX 文件在宿主盘的实际占用）
  - `hostFreeBytes`（宿主 NTFS 分区剩余空间）

### 4.2 日常监测
定期执行 `yugfs doctor` 或 `yugfs volume info <volume-id>`。当宿主剩余空间低于 10 GiB 或 VHDX 分配明显膨胀时，`doctor` 会在 `warnings` 中给出明确提示。

### 4.3 安全压缩步骤（仅在确需回收宿主盘空间时执行）
1. **先清理卷内冗余数据**：移除不再使用的工作空间（`yugfs workspace remove`）与过期基线（`yugfs baseline prune --keep N`）。
2. **确认零占用**：关闭所有正在访问该卷的 IDE、终端、构建进程与 Agent，确认没有任何程序持有卷内文件句柄。
3. **安全卸载镜像**（管理员 PowerShell）：确认安全分离 VHDX（`Dismount-VHD -Path <storage.vhdx>`），切勿在仍有写入或挂载异常时强行断开。
4. **执行离线压缩**（管理员 PowerShell）：
   ```powershell
   Optimize-VHD -Path "D:\YuG-Workspaces\storage.vhdx" -Mode Full
   ```
5. **重新挂载恢复使用**：
   ```powershell
   yugfs volume mount <volume-id>
   ```

> [!CAUTION]
> **严禁在挂载状态下强行压缩、移动或直接删除 `storage.vhdx` 镜像文件！** 直接强行分离可能导致重挂后文件系统数据损坏（详见 [原生卷实验反例](../archive/experiments/native-volume.md)）。若机器条件允许，长期高强度使用推荐直接划分物理分区作为 Windows Dev Drive（ReFS），可彻底避免动态 VHDX 膨胀。

---

## 5. 中断与故障恢复流程

当 `workspace create`、`baseline create` 或大目录传输因 `Ctrl+C`、`Ctrl+Break` 或进程崩溃中断时：

1. **先只读预览残留范围**（绝不盲目手工 `rm -rf`）：
   ```powershell
   yugfs workspace recover --dry-run --json
   yugfs baseline recover --dry-run --json
   ```
2. **核对输出**：确认待清理项仅包含未完成（`Creating` / `Cloning` / `Failed`）的残缺对象与孤立暂存目录。
3. **执行安全清理**：
   ```powershell
   yugfs workspace recover --json
   yugfs baseline recover --json
   ```

### 恢复安全保护机制
- **默认保护用户成果**：已处于 `Ready` 状态、持活跃锁中、或包含未提交修改的工作空间不会被自动删除。
- **损坏记录保护**：若检测到登记记录文件损坏，引擎会自动暂停孤立临时目录清理并明确报错，防止误删归属不明的数据。
- **创建失败现场核对**：若 `workspace create` 失败，请检查返回 JSON 中 `data.workspace` 下的 `directoryCreated`、`workspaceCreated`、`sourceReady`、`cacheComplete` 以及 `transfers[].plan.published` 和 `data.failure`，确认 Git 登记与清理状态后再重试。
