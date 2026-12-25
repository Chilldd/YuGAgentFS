# Project Profiles、BuildFacts 与跨 Commit 缓存复用设计（历史兼容扩展）

> [!WARNING]
> **架构状态说明**：自通用 COW 架构重构（Phase 1–5）完成后，Project Profiles 与 `BuildFacts` **已退出默认工作空间创建主链路**。新版 `yugfs workspace create` 默认采用技术栈无关的通用 Lightweight COW 派生（无需配置、无需语言识别、无需 Baseline）；`profiles.rs` 与 `build_facts.rs` 中未实测的 `maven` / `gradle` / `python` / `cmake` / `go` 启发式及事实采集分支已删除，仅精简保留 `nodejs` / `dotnet` / `rust` / `nsh` 供历史 `baseline` 兼容命令使用。详见 [总体系统架构](architecture.md) 与 [架构变更与迁移指南](../guides/migration.md)。

> [!NOTE]
> 本文档保留作为旧版 Project Profiles 发现规划模型与 `BuildFacts` 历史设计参考。现行通用工作空间与快照用法请参见 [快速上手指南](../guides/getting-started.md)、[Snapshot Engine](snapshot-engine.md) 与 [功能清单](../features.md)。

配套文档：[总体系统架构](architecture.md) · [存储引擎](storage-engine.md) · [工作空间生命周期与安全删除](workspace-lifecycle.md) · [存储能力解耦（NTFS / ReFS）](storage-capability-decoupling.md)

从目标提交自动识别子项目，按用户显式选择的任务决定缓存继承。无配置和未知项目均可用 Standard。可选的 `.yug-workspace.toml` 仅声明数据，显式参数优先于受信配置、检测及内置默认值。未经信任的分支配置不授予任何权限。

优先支持 Rust（Cargo）、NSH、npm、pnpm、Yarn、.NET 和混合仓库；同时内置对 Maven、Gradle、Python、CMake、Go 的只读项目发现与基础事实采集。未经过充分验证的技术栈默认不开放自动缓存继承。创建结果分别报告源码、缓存、准备状态和可供调用方选择的后续命令，不自动执行构建或安装脚本。相关实证见[构建缓存](../archive/experiments/cache-control.md)、[跨栈实验](../archive/experiments/cross-stack.md)和[合并样本](../../benchmarks/results/plan-163619-ddcc52.json)。

---

## 1. 最小边界

Profiles 是 `yugfs-core` 内部的有限规则集（`crates/core/src/workspace/profiles.rs` 及 `profiles/{build_facts,pnpm}.rs`）。输入为 Git 目标树文件清单、显式任务、受信配置、只读采集的 `BuildFacts` 与 Baseline 摘要；输出为逐项传输决策与依据。识别与规划阶段**不执行仓库脚本**，不求值任意 MSBuild 项目，不安装依赖，不读取凭据。

| 数据 | 内容 | 责任方 |
|---|---|---|
| `Project` | 稳定 `id`、相对 `root`、`kind`（技术栈/包管理器标识）、`evidence`、`frameworks` | Profiles 从 Git 提供的目标树只读发现 |
| `Task` | 稳定 `id`、工作目录 `root`、白名单 `command`、`inherit`、`required`、`exclude`、`compatibility`、`activity` | 用户显式选择或受信配置声明，Profiles 解释 |
| `BuildFacts` | 平台、来源提交、技术栈、工具与版本及来源可信度（`FactProvenance`）、工具链指纹、锁文件与依赖指纹、工作区配置摘要、构建配置与目标、缓存语义、受控白名单环境变量与命令/输出事实 | Profiles 从受控版本库只读采集，或由外部可信构建记录显式注入；未知保留 `unknown` |
| `Transfer` | 任务集合、源路径、相对目标路径、存储 `Plan` / 实际 `Counts`、排除规则、活跃锁检查项、pnpm 恢复与树内硬链接拆分标记 | Workspace 汇入 Git、Baseline、Storage 事实后冻结，交给 Storage 执行 |

---

## 2. 发现、选择与合并规则

### 2.1 项目发现与任务规划

1. **受控目标树发现**：从目标 OID 的受控文件发现所有子项目根并按相对路径排序。排除 `.git`、已知产物树、未授权子模块与重解析点，禁止在 `node_modules` 内继续发现项目。
2. **包管理器消歧**：`package.json` 仅说明存在 Node 项目，结合 workspace 声明、`packageManager`、锁文件区分 `npm`、`pnpm`、`yarn`；同一范围出现互斥锁文件且无法确定使用者时返回 `AMBIGUOUS_MANAGER`。框架标签（如 Vite/React/Vue）不直接打开目录继承。
3. **按任务闭包规划**：仅纳入被选任务声明或验证的输出目录；未选任务、工具全局缓存和历史累积目录不进入传输。自定义输出路径（如 Cargo `--target-dir`）须位于允许的工作空间相对路径下，绝不向工作空间外自动复制。
4. **敏感信息硬拒绝**：缓存通道与事实采集均通过 `check_sensitive` 硬拒绝密钥、认证配置、`.env*`、`.npmrc`、`credentials.toml` 及未知凭据流；排除规则取并集，强制安全边界不能被配置放宽。

| 技术栈 | 受控事实与判据 | 现行继承动作 |
|---|---|---|
| `cargo` | `Cargo.lock`、`rust-toolchain(.toml)`、`.cargo/config(.toml)`、profile/target/flags、`--target-dir`、`.cargo-lock` | 支持继承已验证 `target`（含受控树内闭环硬链接 CoW 拆分）；全局 registry / sccache 交由工具自管 |
| `nsh` | `scripts/nsh.mjs`、`Cargo.lock`、工作区配置、`.cargo-lock` | 支持继承 `target`、`.nsh/out`、`.nsh/rust-describe`（`target` 允许闭环硬链接 CoW 拆分） |
| `npm` | `package-lock.json`、Node 平台/配置、安装选项 | 需受控锁文件显式验证；默认排除 `.vite`、`.cache` |
| `pnpm` | `pnpm-lock.yaml`、`pnpm-workspace.yaml`、内部 Junction 与 `.modules.yaml` / `.pnpm-workspace-state-v1.json` | 支持受控依赖树恢复：捕获/派生期间校验并重建内部 Junction，调用 `profiles::pnpm::rebase_metadata` 修正 `virtualStoreDir` 与 `projects` 路径 |
| `yarn` / `dotnet` | 锁文件、`global.json`、`Directory.Build.*` / `Directory.Packages.props` | 默认建议原生安装 / `dotnet restore` 重建，不默认整树继承 `bin`/`obj` |
| `maven` / `gradle` / `python` / `cmake` / `go` / 未知栈 | 仅只读发现项目根与受控锁/配置事实 | 保守不开放默认缓存继承与跨提交复用 |

### 2.2 声明优先级与合并顺序

- **优先级（低 → 高）**：内置默认 → 自动检测 → 受信 `.yug-workspace.toml`（须显式 `--trust-config`）→ 显式 CLI 参数。安全限制（敏感文件排除、不可越界、禁止通过配置放宽 `allow_data_copy`）高于所有来源。
- **合并顺序**：路径规范化 → 按任务筛选 → 强制安全校验 → 合并排除规则（支持 `/` 分隔、`*` 单分量、`/**/` 独立多分量）→ 兼容性评估 → 按发布根去重归并（冲突排除规则或冲突硬链接策略报 `PATH_CONFLICT`）。

---

## 3. `BuildFacts` 事实模型与来源可信度

`BuildFacts`（`crates/core/src/workspace/profiles/build_facts.rs`）以只读摘要形式记录影响构建兼容性的非敏感事实，新增字段均通过 `#[serde(default)]` 保持对旧版 Baseline JSON 的向后兼容反序列化。

### 3.1 来源可信度（`FactProvenance`）

为防止“工具根据项目类型猜出的建议命令”或“旧版缺失字段的 JSON”被误当成真实构建证据，所有关键动态事实均显式标注来源可信度：

| `FactProvenance`（JSON `kebab-case`） | 语义 | `is_verified()` | 允许参与严格兼容校验 |
|---|---|---|---|
| `observed` | 来自实际构建执行或外部可信运行时的真实观测（如 `BuildFacts::with_tool_version`、`with_observed_command` 注入） | `true` | 是 |
| `declared` | 来自受控版本库配置文件（如受信 `.yug-workspace.toml`、`rust-toolchain.toml`、`global.json`、`package.json#packageManager`、`go.mod`）的显式声明 | `true` | 是 |
| `suggested` | 仅由 `profiles::suggest` 按项目类型推断的建议值，未经观测或声明确认 | `false` | **否**（保守判 `unknown`） |
| `unknown` | 来源未知或缺失（也是反序列化旧版 JSON 缺少来源字段时的默认值） | `false` | **否**（保守判 `unknown`） |

### 3.2 `BuildFacts` 字段与语义清单

| 字段（JSON `camelCase`） | 类型 | 说明与采集方式 |
|---|---|---|
| `os` / `arch` | `String` | 构建平台操作系统与 CPU 架构（如 `windows` / `x86_64`） |
| `sourceCommit` | `Option<String>` | 来源 Git 目标树提交 OID |
| `stack` | `Option<String>` | 项目技术栈标识（`cargo`、`nsh`、`npm`、`pnpm`、`yarn`、`dotnet`、`maven`、`gradle`、`python`、`cmake`、`go` 等） |
| `tool` | `Option<String>` | 映射后的主构建工具名（如 `cargo`、`npm`、`pnpm`、`node`、`dotnet`、`mvn`、`gradle`、`python`、`cmake`、`go`） |
| `toolVersion` / `toolVersionSource` | `Option<String>` / `FactProvenance` | 工具版本及其来源；只读采集仅从受控声明文件提取（标记 `declared`），缺失时为 `None` + `unknown`，绝不编造 |
| `toolchainFingerprint` | `Option<String>` | 域前缀 `toolchain-v1\0` 的 SHA-256 指纹，综合 `tool`、已验证的 `toolVersion` 及受控工具链声明文件（`rust-toolchain(.toml)`、`global.json`、`.nvmrc`、`.node-version`）；两者均无时为 `None` |
| `lockFiles` | `BTreeMap<String, String>` | 项目根及工作区根受控锁文件相对路径 → 内容 SHA-256 摘要映射 |
| `dependencyFingerprint` | `Option<String>` | 域前缀 `dep-lock-v1\0` 的 SHA-256 指纹，对 `lockFiles` 排除纯工具链声明文件后的依赖锁集合统一哈希 |
| `configDigest` | `Option<String>` | 仓库根 `.yug-workspace.toml` 的内容摘要 |
| `workspaceConfigFiles` / `workspaceConfigDigest` | `BTreeMap<String, String>` / `Option<String>` | 各技术栈白名单内的受控非敏感构建配置（如 `.cargo/config(.toml)`、`pnpm-workspace.yaml`、`Directory.Build.props`、`CMakePresets.json`、`go.work`）摘要表及 `ws-config-v1\0` 聚合指纹 |
| `buildConfiguration` | `Option<String>` | 从已验证命令参数（如 `--release`/`--profile`/`--config`/`-c`）或白名单环境变量提取的构建配置（如 `dev`/`release`） |
| `buildTarget` | `Option<String>` | 从已验证命令 `--target`、白名单环境变量（如 `CARGO_BUILD_TARGET`、`GOOS`/`GOARCH`）或 `.cargo/config(.toml)` 提取的构建目标三元组 |
| `cacheProfile` | `Option<String>` | 缓存模式标签（`standard` / `lightweight` / `cached-copy` / `auto`） |
| `cacheSemantics` | `BTreeMap<String, CacheRootSemantics>` | 每个规划输出目录的语义分类：`build-artifacts`、`dependency-store`、`framework-cache`、`mixed`、`unknown` |
| `keyEnvVars` / `envFingerprint` | `BTreeMap<String, String>` / `Option<String>` | 按技术栈白名单采集的非敏感环境变量（如 Cargo 的 `CARGO_BUILD_TARGET` / `CARGO_INCREMENTAL` / `CARGO_PROFILE_RELEASE_*` / `RUSTUP_TOOLCHAIN`，Node 的 `NODE_ENV`，Go 的 `GOOS`/`GOARCH`/`CGO_ENABLED`）及 `env-v1\0` 摘要；经 `validate_safe_fact_value` 过滤，拒绝含 `://`、`@`、`token`/`secret`/`password`/`apikey` 或控制字符的值 |
| `command` / `commandSource` | `Vec<String>` / `FactProvenance` | 构建命令参数列表及其来源；未显式声明时 `suggest()` 只能标记为 `suggested`，不可通过 `flags` / `install_options` 严格校验 |
| `outputs` | `Vec<String>` | 归一化去重后的规划缓存输出相对路径列表 |

### 3.3 兼容性评估规则与保守降级原则

`evaluate_compatibility(target, baseline, rules)` 支持 10 个检查维度：`platform`、`lock_graph`、`toolchain`、`flags`、`install_options`、`workspace_config`、`env`、`sdk`、`tfm`、`project_graph`，返回 `CompatibilityResult { status, reasons, checkedRules }`，严重程度按 `eligible (0) < unknown (1) < rebuild (2) < blocked (3)` 合并：

- **可证明不一致 → `rebuild`**：平台、锁文件/依赖指纹、已验证工具链版本/指纹、已验证命令/配置/目标/输出根、工作区配置或白名单环境变量发生变化。
- **缺失必要事实或来源未验证 → 保守判 `unknown`**：任一侧缺少锁文件、缺少已验证工具版本、命令来源为 `suggested`/`unknown`，或检查当前未采集的维度（如 `tfm`），一律判为 `unknown`，**绝不静默提升为 `eligible`**。
- **未支持的规则维度 → `blocked`**。

---

## 4. Baseline 不可变性三层边界

受管 Baseline 发布与校验（`crates/core/src/workspace/baseline/{mod,create,integrity}.rs`）在记录与对外输出中明确声明 `immutabilityMode = "logical-immutable+readonly-attribute+sha256-manifest"` 与 `sourceStabilityNote`，构建三层递进防线并诚实界定非原子快照边界：

1. **第一层：逻辑不可变与并发读写锁**
   - Baseline 仅能通过 `baseline create` 从满足 `--source-stable`、通过活跃构建锁与来源树校验的工作树发布到受管目录 `<管理根>/baselines/<repo-key>/<name>-<short>`；禁止在基线目录原地构建。
   - 并发派生工作空间与 `baseline apply` 时均通过 `BaselineLock::try_shared` 持有共享读锁；删除或裁剪须获取排他写锁，防止读取期间被回收。
2. **第二层：文件系统只读属性保护（防普通误写）**
   - 每个缓存条目发布落盘后，调用 `protect_entry_readonly` → `storage::platform::set_tree_readonly_verified` 为树内所有普通文件置位 `FILE_ATTRIBUTE_READONLY`（跳过重解析点、句柄身份锚定），在记录中标注 `readonlyProtected = true`。
   - **明确边界**：Windows 文件只读属性仅用于拦截普通外部程序与误操作写入，**不替代同权限用户或管理员的 OS 权限隔离**。
3. **第三层：流式 SHA-256 内容完整性校验与篡改检出（`BASELINE_TAMPERED`）**
   - 冻结后对每个条目执行两步锚定：(a) 采集目录树元数据签名 `signature`；(b) 调用 `compute_entry_content_digest` → `hash_tree_contents_verified` 以 `64 KiB` 流式缓冲计算包含相对路径、条目类型、长度、稀疏区间、受控内部 Junction 目标及全部普通文件内容字节的 SHA-256 摘要，持久化为 `BaselineEntry.contentDigest` 与 `fileCount`。
   - 在 `workspace create --baseline`、`baseline apply`、`baseline info` / `verify_baseline_integrity` 读取前，于共享读锁下调用 `ensure_baseline_integrity` 重新计算并比对：
     - 即使外部进程先清除只读属性并执行**同大小、同时间戳**的文件内容改写，也会被 SHA-256 摘要即时检出，阻断消费并返回结构化错误 `BASELINE_TAMPERED`（附带逐条目 `BaselineIntegrityReport`）。
     - 对旧版缺失 `contentDigest` 的历史 Baseline 记录，保留目录身份与元数据核验并输出显式告警（`legacyDigestMissing = true`），不冒充已完成内容哈希校验。
4. **非原子快照声明**
   - ReFS 块克隆为文件级操作，不具备 OS 级原子目录快照能力；来源一致性由调用方 `--source-stable` 声明、采集前后活跃构建锁检查与树签名复核共同保障。

---

## 5. 跨 Commit 缓存复用四级设计方案

不同构建系统对“跨 Commit 增量复用缓存”的容错能力差异巨大：例如 Cargo 的 `target` 目录由 Cargo 自身依据源码与依赖指纹重编受影响 crate，在依赖锁与工具链配置不变时具备极高的跨提交增量复用价值；而 Node 依赖树（含 postinstall 脚本与联接元数据）或 `.NET` `bin`/`obj` 在跨提交复用时极易引入隐性污染或残留文件。

为此，系统在 `build_facts.rs` 与 `apply.rs` 中建立**四级复用层级（`ReuseTier`）**与**按技术栈独立的兼容性策略（`StackCompatibilityPolicy`）**，将“默认严格正确”与“显式可控加速”清晰解耦。

### 5.1 四级复用层级模型（`ReuseTier`）

| 层级（`ReuseTier`） | JSON 标识 | 触发条件与校验要求 | 当前状态 |
|---|---|---|---|
| **L1：同 Commit 严格复用** | `same-commit-strict` | 目标提交 OID 与 Baseline `commit` 完全一致（`BaselineMatch::Exact`），叠加 Baseline 完整性校验与任务配置核验 | **所有受支持技术栈的默认行为**（`workspace create --baseline` 与 `baseline apply` 默认均为此级） |
| **L2：跨 Commit 兼容复用** | `cross-commit-compatible` | 须由调用方显式请求兼容匹配（如 `baseline apply --match compatible`），且目标技术栈策略允许（`allowExplicitCrossCommit == true`）；要求目标与 Baseline 均存在完整 `BuildFacts` 与受控锁文件，且 `platform`、`lock_graph`、`workspace_config`（含 `.yug-workspace.toml` 与工作区配置文件）、`keyEnvVars` 以及任务自定义 `compatibility` 规则全部判定为 `Eligible` | **仅对已验证技术栈（当前为 `cargo` 与 `nsh`）在显式 `--match compatible` 路径开放**；`workspace create --baseline` 仍强制同提交严格匹配 |
| **L3：依赖变更后部分复用** | `partial-after-dep-change` | 当锁文件发生局部增删（如新增少量 crate）时，允许按细粒度缓存语义裁剪并复用未变更子集（例如仅保留构建缓存中仍可安全重用的编译单元或依赖对象），再由原生构建工具增量收敛 | **策略模型预留，当前不自动开放**；后续仅在针对特定技术栈完成脏残留/失效隔离实验验证后，作为显式 opt-in 能力分栈开放 |
| **L4：完全冷构建** | `cold-build` | 不继承任何历史工作空间缓存，仅检出干净 Git Worktree 并由工具原生缓存（如全局 NuGet/Cargo registry/pnpm store）与冷构建完成准备 | **未经充分验证技术栈的默认保守策略**，以及任意不满足 L1/L2 条件时的安全兜底 |

### 5.2 各技术栈独立策略矩阵（`stack_compatibility_policy`）

| 技术栈（`stack`） | 默认跨提交策略（`defaultCrossCommitTier`） | 是否允许显式跨提交复用（`allowExplicitCrossCommit`） | 跨提交必填校验规则（`requiredRules`） | 设计依据 |
|---|---|---|---|---|
| `cargo` | `cross-commit-compatible` | **是**（仅显式 `--match compatible`） | `platform`、`lock_graph`、`workspace_config`（外加调用层强制核验 `config_digest`、`workspace_config_digest`、`key_env_vars` 与非空锁文件） | Cargo `target` 增量缓存自带源码与构建指纹校验；在平台、受控 `Cargo.lock` 与 `.cargo/config(.toml)` / `rust-toolchain` 一致时，跨提交复用安全且显著缩短增量编译耗时 |
| `nsh` | `cross-commit-compatible` | **是**（仅显式 `--match compatible`） | `platform`、`lock_graph`、`workspace_config`（同上强制核验配置与关键环境） | NSH 产物以 Rust/Cargo 构建为主，在平台、受控锁文件与工作区配置一致时支持显式跨提交兼容复用 |
| `npm` / `pnpm` / `yarn` | `same-commit-strict` | **否** | `platform`、`lock_graph`、`workspace_config` | Node 依赖安装树含生命周期钩子、原生二进制构建及 pnpm 联接元数据，跨提交变动易引发隐性脚本或路径漂移，保守限定为同提交严格复用 |
| `dotnet` | `same-commit-strict` | **否** | `platform`、`sdk`、`project_graph` | `.NET` 构建产物强依赖 SDK、TFM（当前未采集）与源码生成器输出，跨提交复用存在残留污染风险，保守限定为同提交复用且默认推荐原生 Restore |
| 其他所有技术栈（`maven`、`gradle`、`python`、`cmake`、`go`、未知栈） | `cold-build` | **否** | `platform`、`lock_graph` | 未经端到端一致性与失效隔离验证，默认保守采用冷构建策略，**绝不开放自动跨提交继承** |

### 5.3 当前默认约束与演进原则

1. **默认严格不变**：`workspace create --baseline` 始终执行同 Commit 严格校验；`baseline apply` 默认 `match_policy = BaselineMatch::Exact`，不因引入四级模型而放松任何默认行为。
2. **任何缺失即保守拒绝**：即便在显式 `--match compatible` 下，若 Baseline 缺少 `BuildFacts`、任一侧缺少受控锁文件、关键规则评定为 `unknown` 或 `rebuild`，均立即拒绝跨提交复用并记录明确原因（配合 `--if-missing skip` 可平稳回退为无缓存构建）。
3. **验证驱动开放**：新纳入任何技术栈的 L2（`cross-commit-compatible`）或 L3（`partial-after-dep-change`）能力前，必须补充对应的实证用例（覆盖源码修改、依赖变更、配置变更、工具链升级与残留清理），严禁仅凭经验放行。
