# 存储能力解耦设计方案：Standard 模式与 ReFS 卷解耦（P2）

> 配套文档：[总体系统架构](architecture.md) · [存储引擎](storage-engine.md) · [受管工作卷](volume-manager.md) · [工作空间生命周期与安全删除](workspace-lifecycle.md)

> [!IMPORTANT]
> 本方案定位为**独立后续里程碑（P2）**的设计蓝图，用于指导后续将纯工作空间管理与 ReFS 块克隆能力解耦。本文档不改变当前已交付版本在 ReFS 受管卷上的既有行为、安全校验与默认契约。

---

## 1. 背景与现状分析

### 1.1 当前实现现状与尚未完成的能力

截至 2026-12-25，代码库对 `Standard` 模式与 ReFS 解耦的**实际实现现状**如下：

- **已部分具备的能力**：
  - `Engine::workspace` 在 `Mode::Standard` 路径下（`crates/core/src/workspace/mod.rs`）已跳过 `volume_of` 检查，改由 `capabilities` + `inspect_layout` 解析卷身份；
  - `workspace::lifecycle::record::resolve_scope` 在当前卷已存在管理根登记记录（`registration(&volume)?.is_some()`）时不再调用 `volume_of`；
  - 统一模式契约已将 `cloneSupported` / `cloneVerified` / `clonedBytes` / `copiedBytes` 与 `requestedMode` / `actualMode` 纳入 `Workspace`、`DeriveReport`、`ExternalApplyReport`、`WorkspaceRecord`、`WorkspaceInfo` 与 `workspace stats`，在未发生块克隆时绝不报告 `lightweight`。
- **尚未实现的能力（仍属后续 M5 里程碑）**：
  1. `yugfs init` 入口仍调用 `layout()` → `volume_of()`，在普通 NTFS 卷上直接返回 `CLONE_UNSUPPORTED`；
  2. `resolve_scope` 在尚未初始化管理根的 NTFS 卷上执行 `workspace list/info/remove/recover/lease` 时仍调用 `volume_of()` 返回 `CLONE_UNSUPPORTED`；
  3. 通用派生 的跨 NTFS 能力协商、`StorageCapability` 显式结构体与 NTFS 端到端全生命周期回归尚未实施。

因此，当前核心耦合点仍集中在 `volume_of(p)` 的两处入口：

1. **`crates/core/src/workspace/mod.rs` 中的 `volume_of(p)`**：
   ```rust
   fn volume_of(p: &Path) -> Result<String> {
       let cap = capabilities(Chain::open(p)?.last())?;
       if !cap.can_clone() {
           return Err(Error::new(
               "CLONE_UNSUPPORTED",
               "probe",
               "工作空间必须使用支持块克隆的 ReFS 卷",
           ).at(p));
       }
       Ok(cap.volume)
   }
   ```
2. **全链路强制经过 `volume_of`**：
   - `workspace::layout()`（供 `init`、`workspace create` 调用）直接调用 `volume_of(repo)`；
   - `workspace::lifecycle::record::resolve_scope()`（供 `workspace list`、`info`、`remove`、`recover`、`lease` 调用）直接调用 `volume_of(&r.main)` 或 `volume_of(&p)`。

### 1.2 带来的实际限制

尽管底层 `Storage Engine` 本身已经同时支持 **Windows ReFS 块克隆后端**与 **Standard Copy 普通读写复制后端**（独立 `yugfs clone --mode copy` / `auto` 与 `yugfs doctor` 在普通 NTFS 卷上均可运行），但 `workspace` 层的上述强耦合导致：

- **纯 Git Worktree（`Mode::Standard`）无法在普通 NTFS 盘使用**：`Standard` 模式完全不发起任何块克隆或构建缓存复制，本应作为无硬件前置条件的通用安全工作空间模式，却在 `volume_of()` 阶段即被 `CLONE_UNSUPPORTED` 拦截。
- **团队与 CI 环境接入成本高**：在尚未配置管理员权限、未创建动态 VHDX 或处于普通 NTFS 开发机/CI Runner 环境时，上层编排器无法统一使用 `yugfs workspace` 的生命周期记录、安全删除、Detached HEAD 保护与 `WorkspaceLease` 能力。
- **后续跨平台演进受阻**：未来扩展 Linux Reflink（Btrfs / XFS）或 macOS APFS 时，同样需要把“工作空间编排与生命周期管理”同“底层卷是否支持 CoW 块克隆”解耦。

---

## 2. 目标能力矩阵（NTFS vs ReFS）

解耦后的目标是让“卷能力”决定**是否允许走块克隆加速**，而不是阻断不依赖块克隆的工作空间生命周期能力：

| 能力域 | 普通本地 NTFS 卷（无块克隆） | ReFS 卷（物理 Dev Drive 或受管动态 VHDX） | 关键边界与说明 |
|---|---|---|---|
| **Git Worktree 创建**（`workspace create --mode standard`） | **完整支持** | **完整支持** | 同卷管理根登记、冲突检查、干净检出验证完全一致 |
| **工作空间生命周期管理**（`init` / `list` / `info` / `remove` / `lease` / `prune-git`） | **完整支持** | **完整支持** | 全部安全删除边界（身份锚定、Detached HEAD、未知忽略文件、受管缓存、租约）在 NTFS 与 ReFS 上**零降级** |
| **工作空间异常恢复**（`workspace recover`） | **完整支持** | **完整支持** | 原子记录、跨权限 `WorkspaceLock` 与 `.yugfs-*` 孤立临时清理不依赖 ReFS |
| **独立文件/目录复制**（`yugfs clone --mode copy` / `auto`） | **支持（Copy 后端）** | **支持（ReFS 块克隆 / Copy 后端）** | 已实现；NTFS 上 `clonedBytes` 恒为 `0`，`Clone`/`CloneOnly` 仍明确拒绝 |
| **Block Cloning（`--mode lightweight` / `FSCTL_DUPLICATE_EXTENTS_TO_FILE`）** | **明确拒绝（`CLONE_UNSUPPORTED`，退出码 `4`）** | **完整支持** | 严禁以普通复制或硬链接冒充块克隆 |
| **受管动态 VHDX 卷管理**（`volume create` / `mount` / `recover` / `automount`） | 仅作为 VHDX 的**宿主目录**（严禁把挂载脱落的宿主目录误作受管卷使用） | 受管卷内部**始终硬要求 ReFS + `can_clone()`** | 卷管理模块的安全约束与 ReFS 校验完全保持不变 |

---

## 3. 核心架构设计

### 3.1 `StorageCapability` 能力抽象与卷定位拆分

在 `crates/core/src/storage/` 中，将当前面向单点判断的 `Capabilities::can_clone()` 演化为结构化的 `StorageCapability` 视图，同时将 `workspace` 层的卷解析拆分为两个语义清晰的步骤：

```mermaid
flowchart LR
    P["输入路径（repo / worktree）"] --> A["volume_identity_of(path)"]
    A --> B["Chain::open + 本地固定卷校验 + Volume GUID 身份"]
    B --> C{"构造 StorageCapability"}
    C --> D["文件/工作空间元操作（init / list / info / remove / recover / lease / Standard）"]
    C --> E["文件传输规划（Capability Negotiation）"]
    E --> F{"支持 block_cloning?"}
    F -- "是（ReFS）" --> G["Lightweight → ReFS CoW Backend"]
    F -- "否（NTFS）" --> H["Lightweight → 拒绝 CLONE_UNSUPPORTED"]
    F -- "否（NTFS）" --> I["显式授权复制 → Standard Copy Backend（如实报告）"]
```

#### 1. `StorageCapability` 抽象模型（设计草案）

保留现有 `Capabilities` JSON 序列化字段完全向后兼容，在其上补充/封装以下能力语义：

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CopyOnWriteSupport {
    /// 支持原生文件级块克隆（Windows ReFS `FSCTL_DUPLICATE_EXTENTS_TO_FILE`，未来含 Reflink/APFS）
    BlockClone,
    /// 不支持原生写时复制（如普通 NTFS）
    None,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageCapability {
    pub volume: String,                  // 唯一卷 GUID（如 \\?\Volume{...}\）
    pub file_system: String,             // "ReFS" | "NTFS" | ...
    pub cluster_bytes: u64,
    pub cow: CopyOnWriteSupport,         // 显式 CoW 能力枚举，不以布尔模糊替代
    pub block_refcounting: bool,         // 兼容既有字段
    pub supports_sparse: bool,           // 是否支持稀疏文件与已分配区间查询
    pub supports_handle_anchoring: bool, // 是否支持基于目录句柄与 ObjectId 的防逃逸锚定
    pub free_bytes: Option<u64>,
}
```

#### 2. 拆分 `volume_of()` 为“身份解析”与“能力校验”

- **`volume_identity_of(path) -> Result<StorageCapability>`**：
  - 仍强制执行完整 `Chain::open(path)`（本地固定卷、禁止路径穿越、禁止非法重解析点、受管入口 `yugfs.volume` 须通过 `verified_root` 核验）；
  - 仅要求文件系统支持句柄对象身份锚定（Windows 下 NTFS 与 ReFS 均支持 `FILE_ID_INFO` 128-bit FileId + `VolumeSerialNumber`），**不再在卷定位阶段无条件拒绝 `!can_clone()`**；
  - 供 `init`、`workspace list/info/remove/recover/lease`、`Mode::Standard` 以及管理根登记复用。
- **`require_block_clone(cap) -> Result<()>`**：
  - 仅在策略协商结果为必须使用原生块克隆时调用；不满足时返回与现有契约一致的 `CLONE_UNSUPPORTED`（退出码 `4`）。

### 3.2 继承策略按后端能力协商

规划器依据卷能力、请求模式和显式复制授权判断可用后端。

| `requestedMode` | 在 ReFS（`cow = BlockClone`）上的行为 | 在 NTFS（`cow = None`）上的行为 |
|---|---|---|
| `standard` | 创建纯 Git Worktree，不传输缓存；`actualMode = standard` | 创建纯 Git Worktree，不传输缓存；`actualMode = standard`（**核心解耦目标**） |
| `lightweight` | 要求存在可共享整簇并走 ReFS 块克隆；无整簇则拒绝 `CLONE_UNSUPPORTED` | **预检直接拒绝 `CLONE_UNSUPPORTED`（退出码 `4`）**，绝不静默改用普通复制或 Standard |

### 3.3 绝对诚实性红线（禁止伪装 CoW）

1. **禁止将普通复制报告为 CoW**：在 NTFS 上执行 `Copy` 后端时，`actualMode` 必须为 `cached-copy`，`backend` 必须为普通复制后端标识，`clonedBytes` 恒为 `0`，`writtenBytes` 如实反映全部写入字节。
2. **禁止使用硬链接冒充轻量级 CoW**：NTFS 硬链接共享同一文件数据块且**不具备写时复制隔离**，工作空间内修改或增量构建会反向污染来源工作树；因此严禁在 NTFS 上以硬链接实现“伪 `lightweight`”模式。
3. **禁止静默隐式大体积物理复制**：在 NTFS 上未经显式 `--allow-copy` 授权绝不悄悄复制数 GB 的 `target` / `node_modules`，防止写爆 SSD 与造成严重 I/O 尖峰。

### 3.4 安全边界零降级原则

解耦仅放宽“非块克隆操作对 ReFS 能力的硬要求”，以下安全防线**全部保持原样、绝不降级**：

1. **受管 ReFS 卷本身不放宽**：`volume::*` 模块（`create`、`mount`、`recover`、`info`、`verified_root`）仍严格要求受管卷必须是支持块克隆的 ReFS 卷。
2. **严防挂载点脱落误入宿主 NTFS**：
   - 宿主目录（如 `D:\YuG-Workspaces`）本身是 NTFS，而受管卷挂载入口为 `D:\YuG-Workspaces\yugfs.volume`。
   - 当受管卷未挂载（重启后尚未执行 `volume mount`）时，`yugfs.volume` 退化为宿主 NTFS 上的空目录；`Chain::open` 对名为 `yugfs.volume` 的路径分量会强制执行 `verified_root` 核验。
   - **硬约束**：解耦后仍严禁跳过 `verified_root`——只要路径经过名为 `yugfs.volume` 的受管入口且当前未挂载到已登记的 ReFS 卷，必须继续阻断，绝不能把“未挂载的受管入口”当成普通 NTFS 目录继续建工作空间。
3. **同卷集中管理根与句柄锚定一致生效**：NTFS 卷上的工作空间同样按卷 GUID 登记唯一管理根（`<registry>/roots/<sha256(volume_guid)>.json`），同样要求工作空间与主仓位于同一卷（防止跨卷路径混乱），同样执行 `Id` 锚定、防重解析点逃逸、跨权限 `WorkspaceLock`、`WorkspaceLease`、Detached HEAD 保护与文件分类安全删除。

---

## 4. 风险评估与缓解措施

| 风险项 | 触发场景与影响 | 缓解设计 |
|---|---|---|
| **挂载点脱落后意外落入宿主 NTFS** | 系统重启后受管 VHDX 未挂载，用户误在 `D:\YuG-Workspaces\yugfs.volume\...` 下执行 `workspace create --mode standard`，若放松入口检查可能把文件写进宿主 NTFS 目录 | 保持 `Chain::open` 中 `MOUNT_NAME`（`yugfs.volume`）强制调用 `verified_root`；同时在 `volume_identity_of` 中禁止把已登记受管卷的 `host_root` 根目录或其未挂载入口初始化为普通 NTFS 管理根 |
| **用户误以为 NTFS 工作空间已获得 CoW 加速** | 在 NTFS 上使用 `standard` 创建工作空间后，误以为缓存已实现零拷贝共享 | 文本输出与 `--json` 明确展示 `storageCapability.cow`、`requestedMode`、`actualMode`、`clonedBytes`、`writtenBytes` 与 `warnings`；`doctor` 明确区分“支持 Standard 工作空间”与“支持 ReFS 块克隆加速” |
| **NTFS 上缓存复制引发磁盘空间耗尽** | 授权普通复制后 复制大型构建目录时，物理占用翻倍写满系统盘 | 复用既有 `volume::capacity` 预检机制，`required_bytes` 按全部 `planned.written_bytes` 计算并强制遵守 `VOLUME_FREE_BLOCK_BYTES` / `VOLUME_FREE_WARN_BYTES` 阈值 |
| **混合卷环境作用域混淆** | 用户同时拥有 NTFS 仓库和 ReFS 受管卷仓库，运行 `workspace list --all` 时跨卷混淆 | 保持管理根按卷 GUID 隔离（`roots/<sha256(volume_guid)>.json`），`--all` 作用域仍限定在当前卷内（文档与提示写明） |
| **CLI JSON Schema v2 破坏性变更** | 为表达存储能力而修改既有字段类型或删除字段 | 严格遵守 [CLI JSON Schema v2 兼容性规则](../../schemas/README.md)：仅新增可选字段（如 `capabilities.cow` 或降级说明），不修改既有必填字段、枚举含义与退出码映射 |

---

## 5. 分阶段演进路线（P2 里程碑）

### Phase 1：能力抽象与 `Standard` 模式解耦（最小闭环）

- 拆分 `workspace/mod.rs` 中的 `volume_of()` 为 `volume_identity_of()` 与 `require_block_clone()`；
- 在 `StorageCapability` 中引入 `CopyOnWriteSupport`，保留既有 `Capabilities` 序列化兼容；
- 解除 `init`、`workspace create --mode standard`、`workspace list/info/remove/recover/lease/prune-git` 对 `can_clone()` 的硬依赖，同时保持 `yugfs.volume` 挂载入口校验与宿主目录隔离保护；
- 更新 `doctor` 输出，区分“工作空间基础可用（NTFS/ReFS）”与“块克隆加速可用（仅 ReFS）”。

### Phase 2：显式复制与容量联动

- 按卷能力和显式授权选择传输方式。
- 申请复制前检查目标卷与宿主可用容量。
- 确保所有 NTFS 传输路径接入 `enforce_volume_capacity` 并严格执行诚实性统计（`clonedBytes == 0`）；
- 扩展 `schemas/yugfs-cli-v2.schema.json`（仅增可选字段）及 `crates/cli/tests/contract.rs` 契约回归。

### Phase 3：多平台准备

- 抽象平台存储后端接口（Windows ReFS / Standard Copy），为后续接入 Linux Reflink（`FICLONE`）与 macOS APFS（`clonefile`）预留能力探测与执行扩展点。

---

## 6. 验收标准

P2 里程碑完成后须满足以下全部验收条件：

1. **NTFS 全生命周期端到端通过**：在普通 NTFS 卷（包含 GitHub Actions `windows-latest` CI 环境）上可直接运行 `init`、`workspace create --mode standard`、`list`、`info`、`lease acquire/list/release`、`remove`、`recover`、`prune-git`，且全部安全删除与故障注入回归测试通过。
2. **诚实性与拒绝边界通过**：
   - NTFS 上执行 `workspace create --mode lightweight` 稳定返回 `CLONE_UNSUPPORTED`（退出码 `4`）；
   - 未授权时禁止隐式复制大型目录。
   - 普通复制的 `clonedBytes` 为 0，`writtenBytes` 记录真实写入量。
3. **受管卷防误入宿主回归通过**：对未挂载的受管 VHDX 入口 `yugfs.volume` 执行 `init` 或 `workspace create --mode standard`，仍被 `verified_root` 拦截并报错，绝不向宿主 NTFS 目录写入工作空间或管理根。
4. **ReFS 既有行为零回归**：现有 ReFS Tier 2 块克隆、快照恢复与受管卷测试全部保持通过。
5. **JSON 契约向后兼容**：`schemas/yugfs-cli-v2.schema.json` 与 `crates/cli/tests/contract.rs` 全量通过，无破坏性字段变更。
